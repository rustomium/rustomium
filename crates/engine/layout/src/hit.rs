//! Hit testing in CSS painting order (CSS 2 Appendix E,
//! <https://www.w3.org/TR/CSS2/zindex.html>), the reverse of what
//! `rustomium_paint` draws: the topmost box under a point is the one painted
//! last. Per stacking context, from the top: child stacking contexts with
//! positive `z-index` (highest first), positioned descendants with
//! `z-index: auto`/`0` and stacking contexts with `z-index: 0` (last in tree
//! order first), inline content, floats, in-flow blocks, stacking contexts
//! with negative `z-index`, then the stacking context's own box. Top-layer
//! elements (modal dialogs, popovers, fullscreen) are above everything.
//!
//! Absolutely positioned boxes are hit as part of the stacking context
//! of their parent, in tree order, where their parent's fragment has a slot
//! for them (`BoxFragment::abspos_slots`), not where their fragment is.
//!
//! Overflow clips are respected (a clipped descendant is only hit inside
//! its clipping ancestors' padding boxes), transforms map the point into
//! the box's untransformed space, `visibility: hidden` and
//! `pointer-events: none` boxes are not hit themselves (their descendants
//! may be).

use rustomium_dom::NodeId;
use rustomium_style::computed::{Position, Visibility};
use rustomium_style::ui::PointerEvents;

use std::collections::HashMap;

use crate::box_tree::PseudoElement;
use crate::fragment::{AbsposSlot, BoxFragment, BoxFragmentKind, Fragment, HitTestResult};
use crate::geom::{Point, Rect};
use crate::transform;

/// Deepest fragment nesting searched (layout already bounds box depth).
const MAX_DEPTH: usize = 2048;

/// The nearest box with a node: what a hit on an anonymous box reports.
type Owner = Option<(NodeId, Option<PseudoElement>)>;

/// An absolutely positioned box painted at its slot: its node and pseudo.
pub(crate) type SlotKey = (NodeId, Option<PseudoElement>);

/// What collecting a stacking context's layers yields, in tree order: a
/// layer, or the slot of an absolutely positioned box (filled with the
/// layers collected where its fragment is).
pub(crate) enum Entry<'a> {
    Layer(Layer<'a>),
    Slot(SlotKey),
}

/// A positioned box or child stacking context, hoisted to its stacking
/// context (as the painter's layers).
pub(crate) struct Layer<'a> {
    frag: &'a BoxFragment,
    /// Absolute origin of the fragment's parent.
    origin: Point,
    /// Overflow clip from boxes between the stacking context and the layer.
    clip: Option<Rect>,
    z: i32,
    /// A real stacking context (else a positioned `z-index: auto` box).
    real: bool,
    owner: Owner,
    /// Not clipped by the overflow of the stacking context's root (see
    /// [`BoxFragment::confines_escaping`]).
    escapes: bool,
}

pub(crate) struct HitTester<'t> {
    pub(crate) point: Point,
    pub(crate) top_layer: &'t [NodeId],
    /// Layers of absolutely positioned boxes painted at a slot that was
    /// not reached yet (it is in a stacking context hit tested later).
    pub(crate) stash: HashMap<SlotKey, Vec<Entry<'t>>>,
}

fn creates_stacking_context(b: &BoxFragment) -> bool {
    b.kind != BoxFragmentKind::Inline
        && (b.style.opacity < 1.0
            || b.transform.is_some()
            || !b.style.backgrounds.mask.layers.is_none()
            || b.style.svg.clip_shape.is_some()
            || b.style.compositing.creates_stacking_context()
            || matches!(b.style.position, Position::Fixed | Position::Sticky)
            || ((b.style.position != Position::Static || b.is_flex_or_grid_item())
                && (b.style.z_index.is_some() || b.style.compositing.will_change("z-index"))))
}

/// Painted as a layer of the stacking context, not with the in-flow content.
fn hoisted(b: &BoxFragment) -> bool {
    creates_stacking_context(b) || (b.is_positioned() && b.kind != BoxFragmentKind::Inline)
}

fn hittable(b: &BoxFragment) -> bool {
    b.style.visibility == Visibility::Visible && b.style.pointer_events != PointerEvents::None
}

fn owner_of(b: &BoxFragment, parent: Owner) -> Owner {
    match b.node {
        Some(n) => Some((n, b.pseudo)),
        None => parent,
    }
}

fn result(o: Owner) -> Option<HitTestResult> {
    o.map(|(node, pseudo)| HitTestResult { node, pseudo })
}

impl<'t> HitTester<'t> {
    /// The box's own area (border box), if it can be hit.
    fn own(&self, b: &BoxFragment, abs: Rect, owner: Owner) -> Option<HitTestResult> {
        (b.kind != BoxFragmentKind::Viewport && hittable(b) && abs.contains(self.point))
            .then(|| result(owner_of(b, owner)))
            .flatten()
    }

    /// Whether the descendants of `b` (at `abs`) can be hit at the point:
    /// overflow clips them to the padding box.
    fn inside_clip(&self, b: &BoxFragment, abs: Rect) -> bool {
        !b.clips_overflow() || abs.deflate(b.border).contains(self.point)
    }

    fn top_layer_index(&self, b: &BoxFragment) -> Option<i32> {
        if self.top_layer.is_empty() {
            return None;
        }
        let node = b.node?;
        let backdrop = match b.pseudo {
            None => false,
            Some(PseudoElement::Backdrop) => true,
            Some(_) => return None,
        };
        let i = self.top_layer.iter().position(|&n| n == node)?;
        let i = i32::try_from(i).unwrap_or(0).min(1 << 20);
        Some(i32::MAX - (1 << 22) + i * 2 + i32::from(!backdrop))
    }

    /// Hit tests a stacking context `sc` whose parent is at `origin`;
    /// `clip` is the overflow clip from its stacking context (in the
    /// coordinate space of `self.point`).
    pub(crate) fn stacking_context(
        &mut self,
        sc: &'t BoxFragment,
        origin: Point,
        clip: Option<Rect>,
        owner: Owner,
        depth: usize,
    ) -> Option<HitTestResult> {
        if depth > MAX_DEPTH {
            return None;
        }
        if clip.is_some_and(|c| !c.contains(self.point)) {
            return None;
        }
        let abs = sc.rect.translate(origin.x, origin.y);
        // Transformed boxes: test the point mapped back into the box's
        // untransformed space (a non-invertible transform is never hit).
        let saved = self.point;
        if sc.kind != BoxFragmentKind::Viewport
            && let Some(m) = &sc.transform
        {
            let inv = transform::invert(&transform::around(m, abs.origin()))?;
            self.point = transform::apply(&inv, self.point);
        }
        // CSS Masking 1 §5.1: the clipped-out part of the box and its
        // descendants is not hit.
        if sc
            .clip_path_shape(abs)
            .is_some_and(|s| !s.contains(self.point.x, self.point.y))
        {
            self.point = saved;
            return None;
        }
        let hit = self.stacking_context_inner(sc, abs, owner_of(sc, owner), depth);
        self.point = saved;
        hit
    }

    fn stacking_context_inner(
        &mut self,
        sc: &'t BoxFragment,
        abs: Rect,
        owner: Owner,
        depth: usize,
    ) -> Option<HitTestResult> {
        // Boxes whose containing block is outside `sc`.
        let escaping: Vec<SlotKey> = if sc.confines_escaping() {
            self.stash.keys().copied().collect()
        } else {
            Vec::new()
        };
        let mut entries = Vec::new();
        self.collect(
            &sc.children,
            sc.abspos_slots.as_deref().map(Vec::as_slice),
            abs.origin(),
            None,
            owner,
            &mut entries,
            depth,
        );
        let mut layers = Vec::new();
        self.fill_slots(entries, &escaping, &mut layers, depth);
        let inside = self.inside_clip(sc, abs);
        if inside {
            // Positive z-index, highest (and, for equal values, last) first.
            let mut positive: Vec<&Layer<'_>> =
                layers.iter().filter(|l| l.real && l.z > 0).collect();
            positive.sort_by_key(|l| l.z);
            for l in positive.iter().rev() {
                if let Some(h) = self.layer(l, depth) {
                    return Some(h);
                }
            }
            for l in layers.iter().rev().filter(|l| !l.real || l.z == 0) {
                if let Some(h) = self.layer(l, depth) {
                    return Some(h);
                }
            }
            if let Some(h) = self.contents(sc, abs, owner, depth) {
                return Some(h);
            }
            let mut negative: Vec<&Layer<'_>> =
                layers.iter().filter(|l| l.real && l.z < 0).collect();
            negative.sort_by_key(|l| l.z);
            for l in negative.iter().rev() {
                if let Some(h) = self.layer(l, depth) {
                    return Some(h);
                }
            }
        } else {
            // Top-layer boxes escape the clip.
            let mut outside: Vec<&Layer<'_>> = layers
                .iter()
                .filter(|l| l.escapes || l.clip.is_none() && l.z > (1 << 30))
                .collect();
            outside.sort_by_key(|l| l.z);
            for l in outside.iter().rev() {
                if let Some(h) = self.layer(l, depth) {
                    return Some(h);
                }
            }
        }
        self.own(sc, abs, owner)
    }

    fn layer(&mut self, l: &Layer<'t>, depth: usize) -> Option<HitTestResult> {
        if l.real {
            return self.stacking_context(l.frag, l.origin, l.clip, l.owner, depth + 1);
        }
        if l.clip.is_some_and(|c| !c.contains(self.point)) {
            return None;
        }
        let abs = l.frag.rect.translate(l.origin.x, l.origin.y);
        self.atomic(l.frag, abs, owner_of(l.frag, l.owner), depth + 1)
    }

    /// A box painted atomically (floats, inline-blocks, flex items, and
    /// positioned `z-index: auto` boxes): its in-flow content, then itself.
    fn atomic(
        &mut self,
        b: &BoxFragment,
        abs: Rect,
        owner: Owner,
        depth: usize,
    ) -> Option<HitTestResult> {
        if depth > MAX_DEPTH {
            return None;
        }
        if self.inside_clip(b, abs)
            && let Some(h) = self.contents(b, abs, owner, depth)
        {
            return Some(h);
        }
        self.own(b, abs, owner)
    }

    /// The in-flow phases of `b`'s descendants, from the top: inline
    /// content, floats, block boxes.
    fn contents(
        &mut self,
        b: &BoxFragment,
        abs: Rect,
        owner: Owner,
        depth: usize,
    ) -> Option<HitTestResult> {
        let o = abs.origin();
        self.inlines(&b.children, o, owner, depth)
            .or_else(|| self.floats(&b.children, o, owner, depth))
            .or_else(|| self.blocks(&b.children, o, owner, depth))
    }

    fn blocks(
        &mut self,
        children: &[Fragment],
        origin: Point,
        owner: Owner,
        depth: usize,
    ) -> Option<HitTestResult> {
        if depth > MAX_DEPTH {
            return None;
        }
        for c in children.iter().rev() {
            let Fragment::Box(b) = c else { continue };
            if hoisted(b)
                || b.is_float
                || b.is_atomic_inline
                || b.is_flex_or_grid_item()
                || b.kind == BoxFragmentKind::Inline
            {
                continue;
            }
            let abs = b.rect.translate(origin.x, origin.y);
            let o = owner_of(b, owner);
            if self.inside_clip(b, abs)
                && let Some(h) = self.blocks(&b.children, abs.origin(), o, depth + 1)
            {
                return Some(h);
            }
            if let Some(h) = self.own(b, abs, owner) {
                return Some(h);
            }
        }
        None
    }

    fn floats(
        &mut self,
        children: &[Fragment],
        origin: Point,
        owner: Owner,
        depth: usize,
    ) -> Option<HitTestResult> {
        if depth > MAX_DEPTH {
            return None;
        }
        for c in children.iter().rev() {
            let Fragment::Box(b) = c else { continue };
            if hoisted(b)
                || b.is_atomic_inline
                || b.is_flex_or_grid_item()
                || b.kind == BoxFragmentKind::Inline
            {
                continue;
            }
            let abs = b.rect.translate(origin.x, origin.y);
            let o = owner_of(b, owner);
            if b.is_float {
                if let Some(h) = self.atomic(b, abs, o, depth + 1) {
                    return Some(h);
                }
                continue;
            }
            if self.inside_clip(b, abs)
                && let Some(h) = self.floats(&b.children, abs.origin(), o, depth + 1)
            {
                return Some(h);
            }
        }
        None
    }

    fn inlines(
        &mut self,
        children: &[Fragment],
        origin: Point,
        owner: Owner,
        depth: usize,
    ) -> Option<HitTestResult> {
        if depth > MAX_DEPTH {
            return None;
        }
        for c in children.iter().rev() {
            match c {
                Fragment::Box(b) => {
                    if hoisted(b)
                        || b.is_float
                        || b.is_atomic_inline
                        || b.kind == BoxFragmentKind::Inline
                    {
                        continue;
                    }
                    let abs = b.rect.translate(origin.x, origin.y);
                    let o = owner_of(b, owner);
                    if b.is_flex_or_grid_item() {
                        if let Some(h) = self.atomic(b, abs, o, depth + 1) {
                            return Some(h);
                        }
                        continue;
                    }
                    if self.inside_clip(b, abs)
                        && let Some(h) = self.inlines(&b.children, abs.origin(), o, depth + 1)
                    {
                        return Some(h);
                    }
                }
                Fragment::Line(l) => {
                    let abs = l.rect.translate(origin.x, origin.y);
                    if let Some(h) = self.line_content(&l.children, abs.origin(), owner, depth + 1)
                    {
                        return Some(h);
                    }
                }
                Fragment::Text(_) => {}
            }
        }
        None
    }

    fn line_content(
        &mut self,
        children: &[Fragment],
        origin: Point,
        owner: Owner,
        depth: usize,
    ) -> Option<HitTestResult> {
        if depth > MAX_DEPTH {
            return None;
        }
        for c in children.iter().rev() {
            match c {
                Fragment::Text(t) => {
                    let abs = t.rect.translate(origin.x, origin.y);
                    if abs.contains(self.point)
                        && t.style.visibility == Visibility::Visible
                        && t.style.pointer_events != PointerEvents::None
                    {
                        match t.node {
                            Some(node) => {
                                return Some(HitTestResult {
                                    node,
                                    pseudo: t.pseudo,
                                });
                            }
                            // (A `text-overflow` ellipsis: what is under it,
                            // as in browsers, else the owner.)
                            None if t.offsets.stops.is_empty() && t.pseudo.is_none() => {}
                            None => return result(owner),
                        }
                    }
                }
                Fragment::Box(b) => {
                    if hoisted(b) {
                        continue;
                    }
                    let abs = b.rect.translate(origin.x, origin.y);
                    let o = owner_of(b, owner);
                    let hit = if b.kind == BoxFragmentKind::Inline {
                        self.line_content(&b.children, abs.origin(), o, depth + 1)
                            .or_else(|| self.own(b, abs, owner))
                    } else {
                        self.atomic(b, abs, o, depth + 1)
                    };
                    if hit.is_some() {
                        return hit;
                    }
                }
                Fragment::Line(l) => {
                    let abs = l.rect.translate(origin.x, origin.y);
                    if let Some(h) = self.line_content(&l.children, abs.origin(), owner, depth + 1)
                    {
                        return Some(h);
                    }
                }
            }
        }
        None
    }

    /// Collects the positioned descendants and child stacking contexts of a
    /// stacking context, as the painter does (in tree order): `children`
    /// of a box with `slots`.
    #[allow(clippy::too_many_arguments)]
    fn collect(
        &mut self,
        children: &'t [Fragment],
        slots: Option<&[AbsposSlot]>,
        origin: Point,
        clip: Option<Rect>,
        owner: Owner,
        out: &mut Vec<Entry<'t>>,
        depth: usize,
    ) {
        if depth > MAX_DEPTH {
            return;
        }
        let slots = slots.unwrap_or(&[]);
        for (i, c) in children.iter().enumerate() {
            push_slots(slots, |index| index as usize == i, out);
            match c {
                Fragment::Box(b) => {
                    if b.in_slot
                        && b.is_abspos
                        && let Some(node) = b.node
                        && self.top_layer_index(b).is_none()
                    {
                        // Hit at its slot (stashed until the slot is reached).
                        let mut own = Vec::new();
                        self.collect_box(b, origin, clip, owner, &mut own, depth);
                        self.stash.insert((node, b.pseudo), own);
                        continue;
                    }
                    self.collect_box(b, origin, clip, owner, out, depth);
                }
                Fragment::Line(l) => {
                    let abs = l.rect.translate(origin.x, origin.y);
                    self.collect(&l.children, None, abs.origin(), clip, owner, out, depth + 1);
                }
                Fragment::Text(_) => {}
            }
        }
        push_slots(slots, |index| index as usize >= children.len(), out);
    }

    fn collect_box(
        &mut self,
        b: &'t BoxFragment,
        origin: Point,
        clip: Option<Rect>,
        owner: Owner,
        out: &mut Vec<Entry<'t>>,
        depth: usize,
    ) {
        if let Some(i) = self.top_layer_index(b) {
            out.push(Entry::Layer(Layer {
                frag: b,
                origin,
                clip: None,
                z: i,
                real: true,
                owner,
                escapes: false,
            }));
            return;
        }
        if creates_stacking_context(b) {
            out.push(Entry::Layer(Layer {
                frag: b,
                origin,
                clip,
                z: b.style.z_index.unwrap_or(0),
                real: true,
                owner,
                escapes: false,
            }));
            return;
        }
        if b.is_positioned() && b.kind != BoxFragmentKind::Inline {
            out.push(Entry::Layer(Layer {
                frag: b,
                origin,
                clip,
                z: 0,
                real: false,
                owner,
                escapes: false,
            }));
        }
        let abs = b.rect.translate(origin.x, origin.y);
        let child_clip = if b.clips_overflow() {
            let pr = abs.deflate(b.border);
            Some(clip.map_or(pr, |c| c.intersect(&pr)))
        } else {
            clip
        };
        self.collect(
            &b.children,
            b.abspos_slots.as_deref().map(Vec::as_slice),
            abs.origin(),
            child_clip,
            owner_of(b, owner),
            out,
            depth + 1,
        );
    }

    /// The layers of `entries`, slots replaced by the stashed layers of
    /// their boxes (the slot of a box not hit at its slot is dropped). A
    /// box's fragment is in its containing block, which is collected before
    /// or with the box's parent (the slot).
    fn fill_slots(
        &mut self,
        entries: Vec<Entry<'t>>,
        escaping: &[SlotKey],
        out: &mut Vec<Layer<'t>>,
        depth: usize,
    ) {
        for e in entries {
            match e {
                Entry::Layer(l) => out.push(l),
                Entry::Slot(key) => {
                    if depth < MAX_DEPTH
                        && let Some(own) = self.stash.remove(&key)
                    {
                        let start = out.len();
                        self.fill_slots(own, escaping, out, depth + 1);
                        if escaping.contains(&key) {
                            out[start..].iter_mut().for_each(|l| l.escapes = true);
                        }
                    }
                }
            }
        }
    }
}

/// Pushes the slots whose index matches.
fn push_slots<'t>(slots: &[AbsposSlot], at: impl Fn(u32) -> bool, out: &mut Vec<Entry<'t>>) {
    for s in slots {
        if at(s.index) {
            out.push(Entry::Slot((s.node, s.pseudo)));
        }
    }
}
