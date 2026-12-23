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
//! With **partial builds** ([`LayoutCache::set_partial_builds`]) a pass
//! does not build all boxes: the box tree finds the elements that changed
//! (the DOM's change log, the computed values and replaced sizes its boxes
//! were built with; see `box_tree::partial`) and builds those and their
//! ancestors; the boxes of all other elements stay in the tree as they
//! are. The matching then only visits the new boxes and their old
//! partners, so the work before layout is proportional to what changed.
//! What the layout crate cannot see, the embedder reports
//! ([`LayoutCache::rebuild_box_tree`]). [`LayoutCache::set_verify`] checks
//! every partial build against a full one.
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
//! Min/max-content sizes of clean boxes are kept as well. The results of a
//! box stay until it is released, also while the pass keeps the layout of
//! a box around it and never gets there: a later change inside that one
//! finds them.
//!
//! Not kept: subtrees with a fieldset's rendered legend (their legend gap
//! is a side table), subgrids (their tracks come from the parent grid),
//! and after web fonts were registered, the layouts of the boxes whose
//! `font-family` names one of their families and of the boxes around
//! them (the box tree stays); after other font changes everything (the
//! cache is dropped).

use std::rc::Rc;

use crate::block::{Cb, PendingAbs, Strut};
use std::sync::Arc;

use crate::box_tree::{BoxId, BoxKind, BoxTree, LayoutBox};
use crate::context::{BoxMap, IntrinsicSizes, LayoutContext};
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
    /// The incoming margins, when the contents read them (see
    /// [`crate::block::Flow::unresolved_reads`]): the layout is kept only
    /// after the same ones.
    pub(crate) incoming: Option<Strut>,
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
    /// Elements whose boxes were built in this pass, and elements whose
    /// boxes were kept without looking at their subtrees.
    pub built_elements: usize,
    pub kept_elements: usize,
    /// Memos of the box tree, and how many the plan looked at (all of
    /// them without the styles' journal).
    pub memos: usize,
    pub memos_looked_at: usize,
    /// Replaced boxes of the previous pass whose natural size the plan
    /// asked the hook for again.
    pub replaced_queried: usize,
    /// Logged DOM changes since the previous pass that the plan looked at.
    pub changes: usize,
    /// Text runs shaped by the pass, and those taken from the shaping
    /// cache.
    pub shaped: u64,
    pub shape_hits: u64,
    /// All boxes were built (no partial build), and why.
    pub full_build: bool,
    pub full_reason: &'static str,
    /// A partial build was checked against a full one (see
    /// [`LayoutCache::set_verify`]).
    pub box_tree_checked: bool,
    /// Clean boxes (unchanged subtrees) found by matching the previous tree.
    pub clean: usize,
    /// Formatting-context layouts kept.
    pub kept_contexts: usize,
    /// In-flow block layouts kept.
    pub kept_blocks: usize,
    /// Formatting-context and block layouts computed.
    pub laid_out: usize,
    /// Inline formatting contexts prepared (text collected and shaped),
    /// and the bytes of their text.
    pub prepared: usize,
    pub prepared_bytes: usize,
    /// Intrinsic sizes taken from the previous pass, and computed.
    pub intrinsic_kept: usize,
    pub intrinsic_computed: usize,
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
    /// Passes build only the boxes of what changed (see
    /// [`LayoutCache::set_partial_builds`]).
    partial: bool,
    /// Partial builds are checked (see [`LayoutCache::set_verify`]).
    verify: bool,
    /// The result of the last check of a partial build.
    pub(crate) box_tree_check: Option<Result<(), String>>,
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

    /// Whether a pass builds only the boxes of the elements that changed
    /// since the previous one, keeping the others (see
    /// `BoxTree::plan`), instead of building all boxes and matching them
    /// against the previous tree. Off by default.
    pub fn set_partial_builds(&mut self, on: bool) {
        self.partial = on;
    }

    pub(crate) fn partial_builds(&self) -> bool {
        self.partial
    }

    /// Whether partial builds are checked against full ones: with partial
    /// builds on, the tree of each such pass is compared with a newly
    /// built one; with partial builds off, a copy of the previous tree is
    /// updated by a partial build and compared with the pass's tree. See
    /// [`LayoutCache::take_box_tree_check`].
    pub fn set_verify(&mut self, on: bool) {
        self.verify = on;
    }

    pub(crate) fn verify(&self) -> bool {
        self.verify
    }

    /// The result of the check of the last pass's partial build, if it
    /// made one and checks are on: `Err` describes the first box that
    /// differs from a full build's (or a fault in the arena).
    pub fn take_box_tree_check(&mut self) -> Option<Result<(), String>> {
        self.box_tree_check.take()
    }

    /// The next pass builds all boxes: something the box tree depends on
    /// changed that neither the DOM's change log nor the styles nor the
    /// sizes of replaced elements show (which elements are form controls
    /// or frames, per [`crate::IntrinsicSizes`]).
    pub fn rebuild_box_tree(&mut self) {
        if let Some(p) = &mut self.prev {
            p.tree.request_rebuild();
        }
    }

    /// The next pass builds the boxes of `elements` in any case: something
    /// they depend on changed that nothing else shows (whether a frame
    /// element shows a document), and nothing outside them depends on it.
    pub fn rebuild_elements(&mut self, elements: impl Iterator<Item = rustomium_dom::NodeId>) {
        if let Some(p) = &mut self.prev {
            p.tree.request_elements(elements);
        }
    }

    /// What is kept, with estimates of the heap bytes of the parts that
    /// are not shared with the styles or the fragment tree (a diagnostic,
    /// see `RUSTOMIUM_MEM_STATS`).
    pub fn kept_size(&self) -> KeptSize {
        let Some(p) = &self.prev else {
            return KeptSize::default();
        };
        let (memos, memo_bytes) = p.tree.memo_size();
        KeptSize {
            boxes: p.tree.len(),
            box_bytes: p.tree.arena_bytes(),
            memos,
            memo_bytes,
            fc: p.results.boxes.iter().map(|r| r.fc.0.len()).sum(),
            block: p.results.boxes.iter().map(|r| r.block.0.len()).sum(),
            intrinsic: p
                .results
                .boxes
                .iter()
                .filter(|r| r.intrinsic.is_some())
                .count(),
        }
    }

    /// Forgets the box tree's memos (memory trims): the next pass builds
    /// every box, and leaves memos again; the kept layouts stay usable.
    pub fn drop_memos(&mut self) {
        if let Some(p) = &mut self.prev {
            p.tree.drop_memos();
        }
    }

    /// Whether a previous layout is kept.
    pub fn is_empty(&self) -> bool {
        self.prev.is_none()
    }

    /// The kept box tree and the results recorded for it, if they were
    /// made with the fonts of `fonts`' generation, or with an earlier one
    /// that only lacked web fonts of some families: then without the
    /// results of the boxes that may use those families and of their
    /// ancestors (see [`forget_font_users`]).
    pub(crate) fn take_previous(
        &mut self,
        fonts: &rustomium_text::FontContext,
    ) -> Option<(BoxTree, PreviousPass)> {
        let mut p = self.prev.take()?;
        if p.font_generation != fonts.generation() {
            let families = fonts.families_changed_since(p.font_generation)?;
            forget_font_users(&p.tree, &mut p.results, &families);
        }
        Some((p.tree, PreviousPass(p.results)))
    }

    pub(crate) fn store(&mut self, tree: BoxTree, font_generation: u64, rec: Recorded) {
        self.prev = Some(Previous {
            tree,
            font_generation,
            results: rec,
        });
    }
}

/// Forgets the results of the boxes of `tree` whose text may use a face of
/// one of `families` (their own `font-family` names one: text boxes have
/// their parent's values) and of all their ancestors, whose layouts
/// depend on theirs. The other boxes keep theirs: their layouts do not
/// depend on those faces (web fonts are not used for fallback).
fn forget_font_users(tree: &BoxTree, rec: &mut Recorded, families: &[String]) {
    if families.is_empty() {
        return;
    }
    let mut forget = |id: BoxId| {
        if let Some(r) = rec.boxes.get_mut(id.index()) {
            *r = BoxResults::default();
        }
    };
    let Some(root) = tree.root() else { return };
    // Post-order: (box, next child to visit, a descendant uses them).
    let mut stack: Vec<(BoxId, usize, bool)> = vec![(root, 0, false)];
    while let Some(top) = stack.last_mut() {
        let (id, next) = (top.0, top.1);
        if let Some(&child) = tree.get(id).children.get(next) {
            top.1 += 1;
            stack.push((child, 0, false));
            continue;
        }
        let (id, _, below) = stack.pop().expect("not empty");
        let uses = below || crate::fonts::font_uses_family(&tree.get(id).style.font, families);
        if uses {
            forget(id);
            if let Some(parent) = stack.last_mut() {
                parent.2 = true;
            }
        }
    }
}

/// See [`LayoutCache::kept_size`].
#[derive(Debug, Default, Clone, Copy)]
pub struct KeptSize {
    /// Boxes of the kept tree, and the bytes of its arena (boxes, slots,
    /// child lists).
    pub boxes: usize,
    pub box_bytes: usize,
    /// Memos of box generation (see `BoxTree::plan`) and their bytes.
    pub memos: usize,
    pub memo_bytes: usize,
    /// Recorded formatting-context and block layouts, and intrinsic sizes.
    pub fc: usize,
    pub block: usize,
    pub intrinsic: usize,
}

/// The results of the previous pass, while the next one runs.
#[derive(Debug)]
pub(crate) struct PreviousPass(Recorded);

/// The layout results kept between passes, by box ([`BoxId::index`]).
///
/// A pass updates them in place, so it costs nothing for the boxes it does
/// not look at; those inside a kept layout keep their own results, for the
/// pass that changes something next to them.
#[derive(Debug, Default)]
pub(crate) struct Recorded {
    boxes: Vec<BoxResults>,
}

/// What is kept for a box. A clean box is what it was when its results
/// were recorded, so they stay valid until the box is released.
#[derive(Debug, Default)]
struct BoxResults {
    /// When the box was made ([`BoxTree::born`]): the results of another
    /// box that had the slot before are not this one's.
    born: u32,
    /// The last pass that looked the layouts of the box up.
    visited: u32,
    fc: Entries<FcEntry>,
    block: Entries<BlockEntry>,
    intrinsic: Option<IntrinsicSizes>,
}

/// Kept layouts of a box with the pass that last used each. After a pass
/// that looked them up, those it used are left.
#[derive(Debug)]
struct Entries<T>(Vec<(u32, Rc<T>)>);

impl<T> Default for Entries<T> {
    fn default() -> Self {
        Entries(Vec::new())
    }
}

impl<T> Entries<T> {
    /// The entry that satisfies `wanted`, used by `pass` from now on, and
    /// whether the pass had used it before.
    fn find(&mut self, pass: u32, wanted: impl Fn(&T) -> bool) -> Option<(Rc<T>, bool)> {
        let find = |now: bool| {
            self.0
                .iter()
                .position(|(p, e)| (*p == pass) == now && wanted(e))
        };
        if let Some(i) = find(true) {
            return Some((self.0[i].1.clone(), true));
        }
        let (_, e) = self.0.remove(find(false)?);
        self.push(pass, e.clone());
        Some((e, false))
    }

    /// Adds an entry used by `pass`, in the place of the oldest of
    /// [`MAX_ENTRIES`] of that pass.
    fn push(&mut self, pass: u32, e: Rc<T>) {
        if self.0.iter().filter(|(p, _)| *p == pass).count() >= MAX_ENTRIES
            && let Some(i) = self.0.iter().position(|(p, _)| *p == pass)
        {
            self.0.remove(i);
        }
        // (Nearly always the only one.)
        if self.0.is_empty() {
            self.0.reserve_exact(1);
        }
        self.0.push((pass, e));
    }
}

/// Per-pass incremental state (in the [`LayoutContext`]).
#[derive(Debug)]
pub(crate) struct PassState<'p> {
    tree: &'p BoxTree,
    rec: Recorded,
    /// The boxes whose layouts this pass looked up.
    visited: Vec<BoxId>,
    pub(crate) stats: IncrementalStats,
}

impl<'p> PassState<'p> {
    /// The state of a pass over `tree`, which was updated
    /// ([`update_tree`]) from the tree `prev` was recorded with.
    pub(crate) fn new(prev: Option<PreviousPass>, tree: &'p BoxTree) -> PassState<'p> {
        let mut stats = IncrementalStats {
            boxes: tree.len(),
            ..IncrementalStats::default()
        };
        if prev.is_some() {
            stats.clean = tree.kept();
            stats.incremental = true;
        }
        let mut rec = prev.map(|p| p.0).unwrap_or_default();
        for &i in tree.released() {
            if let Some(r) = rec.boxes.get_mut(i as usize) {
                *r = BoxResults::default();
            }
        }
        rec.boxes
            .resize_with(tree.slot_count(), BoxResults::default);
        PassState {
            tree,
            rec,
            visited: Vec::new(),
            stats,
        }
    }

    /// Ends the pass, which asked for the min/max-content sizes
    /// `intrinsic`: what it recorded for the next one, and its counters.
    pub(crate) fn finish(
        mut self,
        intrinsic: &BoxMap<IntrinsicSizes>,
    ) -> (Recorded, IncrementalStats) {
        let pass = self.tree.pass();
        for (&id, &sizes) in intrinsic {
            self.results(id).intrinsic = Some(sizes);
        }
        for id in std::mem::take(&mut self.visited) {
            let r = self.results(id);
            r.fc.0.retain(|(p, _)| *p == pass);
            r.block.0.retain(|(p, _)| *p == pass);
        }
        (self.rec, self.stats)
    }

    /// The results kept for box `id` (empty for a new box).
    fn results(&mut self, id: BoxId) -> &mut BoxResults {
        let born = self.tree.born(id);
        let r = &mut self.rec.boxes[id.index()];
        if r.born != born {
            *r = BoxResults {
                born,
                ..BoxResults::default()
            };
        }
        r
    }

    /// [`PassState::results`], to look a layout up or add one.
    fn layouts(&mut self, id: BoxId) -> &mut BoxResults {
        let pass = self.tree.pass();
        if std::mem::replace(&mut self.results(id).visited, pass) != pass {
            self.visited.push(id);
        }
        self.results(id)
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
        // (Nothing was built, or the root element's box was kept.)
        (Some(o), Some(n)) if o == n => Some(n),
        (Some(o), Some(n)) => {
            if tree.is_kept(n) || !same_key(tree.get(o), tree.get(n)) {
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

/// Releases old box `id` and its descendants, except the subtrees this
/// pass uses as they are, somewhere else in the tree
/// ([`BoxTree::is_spliced`]).
fn release_subtree(tree: &mut BoxTree, id: BoxId) {
    let mut stack = vec![id];
    while let Some(id) = stack.pop() {
        if tree.is_spliced(id) {
            continue;
        }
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
        let window = j..old_children.len().min(j + LOOKAHEAD);
        let found = if tree.is_kept(nc) {
            // A subtree a partial build left as it is: itself or nothing.
            window.into_iter().find(|&k| old_children[k] == nc)
        } else {
            window.into_iter().find(|&k| {
                !tree.is_spliced(old_children[k])
                    && same_key(tree.get(old_children[k]), tree.get(nc))
            })
        };
        match found {
            Some(k) => {
                // The old children skipped over find no partner.
                for &s in &old_children[j..k] {
                    release_subtree(tree, s);
                }
                skipped |= k != j;
                let c = if old_children[k] == nc {
                    tree.mark_seen(nc);
                    true
                } else {
                    let c = match_box(tree, old_children[k], nc, anonymous, depth + 1);
                    if c {
                        tree.get_mut(n).children[i] = old_children[k];
                    }
                    c
                };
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
        tree.release_replaced(n, o);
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
        let pass = s.tree.pass();
        let (e, again) = s.layouts(id).fc.find(pass, |e| e.inputs == *inputs)?;
        s.stats.kept_contexts += 1;
        let pending = if again {
            e.pending.clone()
        } else {
            claimed(&e.pending)
        };
        Some((e.frag.clone(), pending))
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
        let pass = s.tree.pass();
        s.layouts(id).fc.push(pass, e);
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
        let pass = s.tree.pass();
        let (e, again) = s.layouts(id).block.find(pass, |e| e.cb == cb)?;
        s.stats.kept_blocks += 1;
        let pending = if again {
            e.pending.clone()
        } else {
            claimed(&e.pending)
        };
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
        let pass = s.tree.pass();
        s.layouts(id).block.push(pass, Rc::new(entry));
    }

    /// Min/max-content sizes of clean box `id` from an earlier pass.
    pub(crate) fn kept_intrinsic(&self, id: BoxId) -> Option<IntrinsicSizes> {
        let s = self.incremental.as_ref()?;
        let r = &s.rec.boxes[id.index()];
        r.intrinsic.filter(|_| r.born == s.tree.born(id))
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::sync::Arc;

    use rustomium_dom::{Dom, Namespace, NodeId};
    use rustomium_style::computed::{ComputedValues, ElementStyles, StyleLookup};
    use rustomium_text::FontContext;

    use crate::testing::SimpleStyler;
    use crate::{
        IntrinsicSizes, LayoutCache, LayoutOptions, Size, first_difference, layout_incremental,
        layout_with_options,
    };

    /// Legend gaps compare within rounding, like the geometry (a gap of
    /// 7.500001 instead of 7.5 was a layout difference), and a gap that is
    /// missing or elsewhere is one.
    #[test]
    fn legend_gaps_compare_within_rounding() {
        let html = "<fieldset><legend>Legend</legend>inside</fieldset>";
        let (dom, doc) = Dom::parse_html(html, Default::default());
        let mut fonts = FontContext::bundled_only();
        let options = LayoutOptions {
            viewport: Size::new(800.0, 600.0),
            intrinsic_sizes: None,
        };
        let styles = SimpleStyler::new(
            &dom,
            doc,
            "fieldset, legend { display: block } fieldset { border: 2px solid }",
        );
        let a = layout_with_options(&dom, doc, &styles, &mut fonts, options);
        assert_eq!(a.legend_gaps.len(), 1);
        let mut b = a.clone();
        for g in b.legend_gaps.values_mut() {
            g.border_offset += 1e-6;
        }
        assert_eq!(first_difference(&a, &b, &dom), None);
        for g in b.legend_gaps.values_mut() {
            g.x1 += 1.0;
        }
        assert!(first_difference(&a, &b, &dom).is_some_and(|d| d.starts_with("legend gaps")));
        b.legend_gaps.clear();
        assert!(first_difference(&a, &b, &dom).is_some());
    }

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

    /// Styles that keep their allocations where the values stay the same,
    /// as an embedder's restyle does.
    struct Stable(HashMap<NodeId, ElementStyles>);

    impl StyleLookup for Stable {
        fn element_styles(&self, element: NodeId) -> Option<&ElementStyles> {
            self.0.get(&element)
        }
    }

    fn restyle(dom: &Dom, doc: NodeId, css: &str, prev: &Stable) -> Stable {
        let fresh = SimpleStyler::new(dom, doc, css);
        let keep = |new: &mut Arc<ComputedValues>, old: &Arc<ComputedValues>| {
            if **new == **old {
                *new = old.clone();
            }
        };
        let keep_opt = |new: &mut Option<Arc<ComputedValues>>,
                        old: &Option<Arc<ComputedValues>>| {
            if let (Some(n), Some(o)) = (new, old) {
                keep(n, o);
            }
        };
        let mut out = HashMap::new();
        for n in dom.descendants(doc) {
            let Some(es) = fresh.element_styles(n) else {
                continue;
            };
            let mut es = es.clone();
            if let Some(old) = prev.0.get(&n) {
                keep(&mut es.primary, &old.primary);
                keep_opt(&mut es.before, &old.before);
                keep_opt(&mut es.after, &old.after);
                keep_opt(&mut es.marker, &old.marker);
            }
            out.insert(n, es);
        }
        Stable(out)
    }

    fn by_id(dom: &Dom, id: &str) -> NodeId {
        dom.all_nodes()
            .find(|&n| dom.get_attribute(n, "id") == Some(id))
            .unwrap_or_else(|| panic!("no #{id}"))
    }

    /// The results inside a kept layout stay: a change there, passes
    /// later, lays out the boxes around it only.
    #[test]
    fn results_inside_kept_layouts_stay() {
        use std::fmt::Write as _;
        let mut html = String::from("<div id=a>a</div><div id=list style='overflow: hidden'>");
        for i in 0..50 {
            let _ = write!(html, "<div id=i{i}><p>item</p><p>{i}</p></div>");
        }
        html.push_str("</div>");
        let (mut dom, doc) = Dom::parse_html(&html, Default::default());
        let mut fonts = FontContext::bundled_only();
        let options = LayoutOptions {
            viewport: Size::new(800.0, 600.0),
            intrinsic_sizes: None,
        };
        let mut cache = LayoutCache::new();
        cache.set_partial_builds(true);
        let mut styles = restyle(&dom, doc, "", &Stable(HashMap::new()));
        layout_incremental(&dom, doc, &styles, &mut fonts, options, &mut cache);
        let all = cache.stats.laid_out;
        assert!(all > 150, "{all}");
        let kept = cache.kept_size();
        for id in ["a", "a", "i7", "a", "i9", "i7"] {
            let mut n = by_id(&dom, id);
            while let Some(c) = dom.first_child(n) {
                n = c;
            }
            dom.replace_data(n, 0, 0, "x");
            styles = restyle(&dom, doc, "", &styles);
            let incremental =
                layout_incremental(&dom, doc, &styles, &mut fonts, options, &mut cache);
            let full = layout_with_options(&dom, doc, &styles, &mut fonts, options);
            assert_eq!(first_difference(&incremental, &full, &dom), None);
            assert!(cache.stats.laid_out < 10, "#{id}: {:?}", cache.stats);
            // (Nothing piles up.)
            let now = cache.kept_size();
            assert_eq!((now.fc, now.block), (kept.fc, kept.block), "#{id}");
        }
        // Boxes that go away take their results along.
        dom.remove(by_id(&dom, "list"));
        styles = restyle(&dom, doc, "", &styles);
        layout_incremental(&dom, doc, &styles, &mut fonts, options, &mut cache);
        let now = cache.kept_size();
        assert!(now.fc + now.block < 10, "{now:?}");
    }

    /// After a web font is registered, only the boxes whose
    /// `font-family` names its family (and the boxes around them) are laid
    /// out again; the result is a full layout's with the new font.
    #[test]
    fn web_fonts_relay_out_the_boxes_that_use_them() {
        use std::fmt::Write as _;
        const AHEM: &[u8] = include_bytes!("../../text/tests/fixtures/ahem-subset.woff2");
        let mut html =
            String::from("<div id=icon><span style='font-family: Web Ahem'>AB</span></div>");
        for i in 0..50 {
            let _ = write!(html, "<div><p>item {i}</p></div>");
        }
        let (dom, doc) = Dom::parse_html(&html, Default::default());
        let mut fonts = FontContext::bundled_only();
        let options = LayoutOptions {
            viewport: Size::new(800.0, 600.0),
            intrinsic_sizes: None,
        };
        let mut cache = LayoutCache::new();
        cache.set_partial_builds(true);
        let styles = restyle(&dom, doc, "", &Stable(HashMap::new()));
        layout_incremental(&dom, doc, &styles, &mut fonts, options, &mut cache);
        let all = cache.stats.laid_out;
        assert!(all > 100, "{all}");
        fonts
            .register_web_font(AHEM, &rustomium_text::WebFontFace::new("Web Ahem"))
            .expect("registers");
        let incremental = layout_incremental(&dom, doc, &styles, &mut fonts, options, &mut cache);
        let full = layout_with_options(&dom, doc, &styles, &mut fonts, options);
        assert_eq!(first_difference(&incremental, &full, &dom), None);
        assert!(cache.stats.laid_out < 10, "{:?}", cache.stats);
        assert_eq!(
            cache.stats.built, 0,
            "the box tree stays: {:?}",
            cache.stats
        );
        // Other font changes drop everything.
        fonts.clear_web_fonts();
        let incremental = layout_incremental(&dom, doc, &styles, &mut fonts, options, &mut cache);
        let full = layout_with_options(&dom, doc, &styles, &mut fonts, options);
        assert_eq!(first_difference(&incremental, &full, &dom), None);
        assert_eq!(cache.stats.laid_out, all);
    }

    /// Says which `<object>` elements show a document.
    struct Frames(Vec<NodeId>);

    impl IntrinsicSizes for Frames {
        fn intrinsic_size(&self, _node: NodeId) -> Option<Size> {
            None
        }

        fn embeds_document(&self, node: NodeId) -> bool {
            self.0.contains(&node)
        }
    }

    const PAGE: &str = "<div id=a><p id=p>one <b id=b>bold</b></p><p>two</p></div>\
        <ol id=ol><li id=l1>x</li><li id=l2>y</li><li id=l3>z</li></ol>\
        <object id=o>fallback</object><div id=tail><span>s</span> t</div>";

    /// A partial build builds the changed elements and their ancestors,
    /// and whatever a changed list counter reaches; the result is the tree
    /// a full build makes (checked by `set_verify`).
    #[test]
    fn partial_builds_build_what_changed() {
        let (mut dom, doc) = Dom::parse_html(PAGE, Default::default());
        let mut fonts = FontContext::bundled_only();
        let options = LayoutOptions {
            viewport: Size::new(800.0, 600.0),
            intrinsic_sizes: None,
        };
        let mut cache = LayoutCache::new();
        cache.set_partial_builds(true);
        cache.set_verify(true);
        let mut styles = restyle(&dom, doc, "", &Stable(HashMap::new()));
        layout_incremental(&dom, doc, &styles, &mut fonts, options, &mut cache);
        assert!(cache.stats.full_build);
        assert_eq!(
            cache.take_box_tree_check(),
            None,
            "a full build has no check"
        );
        let all = cache.stats.boxes;
        let mut pass = |dom: &Dom, css: &str, cache: &mut LayoutCache| {
            styles = restyle(dom, doc, css, &styles);
            let incremental = layout_incremental(dom, doc, &styles, &mut fonts, options, cache);
            let full = layout_with_options(dom, doc, &styles, &mut fonts, options);
            assert_eq!(first_difference(&incremental, &full, dom), None);
            assert_eq!(cache.take_box_tree_check(), Some(Ok(())));
            assert!(!cache.stats.full_build, "{:?}", cache.stats);
            cache.stats
        };
        // Nothing changed: nothing is built, every box is clean.
        let stats = pass(&dom, "", &mut cache);
        assert_eq!((stats.built, stats.clean, stats.laid_out), (0, all, 0));
        // Text: the paragraph's boxes, on the path to the root.
        let text = dom.first_child(by_id(&dom, "b")).expect("text");
        dom.replace_data(text, 0, 4, "bolder");
        let stats = pass(&dom, "", &mut cache);
        assert_eq!(stats.built_elements, 5, "html, body, #a, #p, #b: {stats:?}");
        assert!(stats.built < all / 2, "{stats:?}");
        assert_eq!(stats.boxes, all);
        // A style: the element and its ancestors.
        let stats = pass(&dom, "#tail { width: 100px }", &mut cache);
        assert_eq!(stats.built_elements, 3, "html, body, #tail: {stats:?}");
        // A removed list item renumbers the following ones.
        let l1 = by_id(&dom, "l1");
        dom.remove(l1);
        let stats = pass(&dom, "#tail { width: 100px }", &mut cache);
        assert_eq!(
            stats.built_elements, 5,
            "html, body, ol, two items: {stats:?}"
        );
        // With bullets the following items keep their boxes.
        pass(
            &dom,
            "#tail { width: 100px } ol { list-style-type: disc }",
            &mut cache,
        );
        let l2 = by_id(&dom, "l2");
        dom.remove(l2);
        let stats = pass(
            &dom,
            "#tail { width: 100px } ol { list-style-type: disc }",
            &mut cache,
        );
        assert_eq!(stats.built_elements, 3, "html, body, ol: {stats:?}");
        // A decoration reaches every descendant.
        let stats = pass(
            &dom,
            "#tail { width: 100px } ol { list-style-type: disc } #a { text-decoration: underline }",
            &mut cache,
        );
        assert_eq!(
            stats.built_elements, 6,
            "html, body, #a and below: {stats:?}"
        );
    }

    /// An input the layout crate cannot see changes without the embedder
    /// asking for a full build: the check of the partial build reports the
    /// stale box, and a full build repairs the tree.
    #[test]
    fn a_missed_change_is_reported() {
        let (dom, doc) = Dom::parse_html(PAGE, Default::default());
        let mut fonts = FontContext::bundled_only();
        let object = by_id(&dom, "o");
        let styles = restyle(&dom, doc, "", &Stable(HashMap::new()));
        let mut cache = LayoutCache::new();
        cache.set_partial_builds(true);
        cache.set_verify(true);
        let none = Frames(Vec::new());
        let shown = Frames(vec![object]);
        fn with(hook: &Frames) -> LayoutOptions<'_> {
            LayoutOptions {
                viewport: Size::new(800.0, 600.0),
                intrinsic_sizes: Some(hook),
            }
        }
        layout_incremental(&dom, doc, &styles, &mut fonts, with(&none), &mut cache);
        // The object shows a document now (a replaced box instead of its
        // fallback content), and nobody said so.
        let stale = layout_incremental(&dom, doc, &styles, &mut fonts, with(&shown), &mut cache);
        let full = layout_with_options(&dom, doc, &styles, &mut fonts, with(&shown));
        let check = cache.take_box_tree_check().expect("checked");
        let difference = check.expect_err("the stale box is found");
        assert!(difference.contains("<object#o>"), "{difference}");
        assert!(first_difference(&stale, &full, &dom).is_some());
        cache.rebuild_box_tree();
        let repaired = layout_incremental(&dom, doc, &styles, &mut fonts, with(&shown), &mut cache);
        assert!(cache.stats.full_build);
        assert_eq!(cache.stats.full_reason, "requested");
        assert_eq!(first_difference(&repaired, &full, &dom), None);
        // The sizes of a replaced box are asked for again in every pass.
        let stats = {
            layout_incremental(&dom, doc, &styles, &mut fonts, with(&shown), &mut cache);
            cache.stats
        };
        assert_eq!((stats.full_build, stats.built), (false, 0), "{stats:?}");
        assert_eq!(cache.take_box_tree_check(), Some(Ok(())));
    }

    /// With partial builds off, verification runs the partial build on a
    /// copy of the tree.
    #[test]
    fn partial_builds_are_checked_on_a_copy() {
        let (mut dom, doc) = Dom::parse_html(PAGE, Default::default());
        let mut fonts = FontContext::bundled_only();
        let options = LayoutOptions {
            viewport: Size::new(800.0, 600.0),
            intrinsic_sizes: None,
        };
        let mut cache = LayoutCache::new();
        cache.set_verify(true);
        let styles = restyle(&dom, doc, "", &Stable(HashMap::new()));
        layout_incremental(&dom, doc, &styles, &mut fonts, options, &mut cache);
        let text = dom.first_child(by_id(&dom, "b")).expect("text");
        dom.replace_data(text, 0, 4, "bolder");
        let styles = restyle(&dom, doc, "", &styles);
        layout_incremental(&dom, doc, &styles, &mut fonts, options, &mut cache);
        assert!(cache.stats.full_build && cache.stats.box_tree_checked);
        assert!(cache.stats.built >= cache.stats.boxes, "{:?}", cache.stats);
        assert_eq!(cache.take_box_tree_check(), Some(Ok(())));
    }

    /// A change log much longer than the tree is not looked through (most
    /// of it is another document's here): the boxes are built afresh.
    #[test]
    fn a_long_change_log_builds_afresh() {
        let (mut dom, doc) = Dom::parse_html(PAGE, Default::default());
        let mut fonts = FontContext::bundled_only();
        let options = LayoutOptions {
            viewport: Size::new(800.0, 600.0),
            intrinsic_sizes: None,
        };
        let mut cache = LayoutCache::new();
        cache.set_partial_builds(true);
        let styles = restyle(&dom, doc, "", &Stable(HashMap::new()));
        layout_incremental(&dom, doc, &styles, &mut fonts, options, &mut cache);
        let other = dom.create_document();
        let element = dom.create_element(other, Some(Namespace::Html), None, "p", Vec::new());
        dom.set_attribute(element, "title", "0");
        layout_incremental(&dom, doc, &styles, &mut fonts, options, &mut cache);
        assert!(!cache.stats.full_build, "{:?}", cache.stats);
        for i in 0..5000 {
            dom.set_attribute(element, "title", &i.to_string());
        }
        let tree = layout_incremental(&dom, doc, &styles, &mut fonts, options, &mut cache);
        assert!(cache.stats.full_build, "{:?}", cache.stats);
        assert_eq!(cache.stats.full_reason, "long change log");
        assert!(cache.stats.changes >= 5000, "{:?}", cache.stats);
        let full = layout_with_options(&dom, doc, &styles, &mut fonts, options);
        assert_eq!(first_difference(&tree, &full, &dom), None);
    }
}
