//! Anchor positioning (CSS Anchor Positioning 1).
//!
//! <https://drafts.csswg.org/css-anchor-position-1/>
//!
//! An absolutely positioned box that uses anchor functions, `position-area`,
//! `anchor-center` or position options is placed by [`layout`]: each
//! position option (the base style first) becomes a plain style (anchor
//! functions evaluated, `position-area` turned into a containing block,
//! try tactics applied) and is laid out until one fits its inset-modified
//! containing block. Anchor boxes are looked up in the containing block's
//! fragment, which holds every acceptable anchor when the box is placed:
//! boxes laid out earlier in its subtree.
//!
//! Gaps: vertical writing modes (laid out from a transposed tree) do not
//! anchor; scroll offsets are not compensated for; `position-visibility:
//! anchors-visible` only checks clipping by ancestors of the anchor.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use rustomium_dom::{Dom, NodeId};
use rustomium_style::anchor::{
    AnchorCalc, AnchorProp, AnchorQuery, AnchorScope, AnchorSide, AnchorSizeKind, AreaAxis,
    AreaRef, AreaSpan, ComputedAnchor, PositionAnchor, PositionArea, TryFallback, TryOrder,
    TryTactic, visibility,
};
use rustomium_style::computed::{
    AlignKeyword, Alignment, ComputedValues, Direction, LengthPercentage, LengthPercentageAuto,
    MaxSize, Position, Size, Visibility,
};

use crate::block::{PendingAbs, StaticAlign};
use crate::box_tree::{BoxId, BoxKind, BoxTree, PseudoElement};
use crate::context::LayoutContext;
use crate::fragment::{BoxFragment, Fragment};
use crate::geom::{Point, Rect};

/// An element (or pseudo-element).
type Key = (NodeId, Option<PseudoElement>);

/// A box with an `anchor-name`.
#[derive(Debug, Clone, Copy)]
struct Candidate {
    key: Key,
    id: BoxId,
    /// The box whose `anchor-scope` limits the name (queries must come
    /// from its subtree).
    scope: Option<BoxId>,
    /// The element's tree scope (its shadow root; `None`: the document).
    tree: Option<NodeId>,
}

/// The anchors of a document, built once per layout pass when it uses
/// anchor positioning.
#[derive(Debug, Default)]
pub(crate) struct AnchorIndex {
    /// Pre-order position and the end of the subtree of every box.
    order: HashMap<BoxId, (u32, u32)>,
    /// The first box of each element.
    boxes: HashMap<Key, BoxId>,
    /// Boxes by anchor name, in tree order.
    names: HashMap<Arc<str>, Vec<Candidate>>,
    /// Implicit anchor elements of positioned boxes.
    implicit: HashMap<BoxId, Key>,
    /// The tree scopes whose anchor names positioned boxes see: their own
    /// and those of the shadow hosts around it (tree-scoped names,
    /// approximated by the scope of the element with the name).
    sees: HashMap<BoxId, Vec<Option<NodeId>>>,
}

/// Whether `s` takes part in anchor positioning.
fn interesting(s: &ComputedValues, initial: &Arc<rustomium_style::anchor::AnchorValues>) -> bool {
    !Arc::ptr_eq(&s.anchor, initial)
        || s.justify_self.keyword == AlignKeyword::AnchorCenter
        || s.align_self.keyword == AlignKeyword::AnchorCenter
}

fn is_abspos(s: &ComputedValues) -> bool {
    matches!(s.position, Position::Absolute | Position::Fixed)
}

/// Builds the anchor index of `tree` (`None` when nothing anchors).
pub(crate) fn build_index(tree: &BoxTree, dom: &Dom) -> Option<AnchorIndex> {
    let root = tree.root()?;
    let initial = rustomium_style::anchor::initial();
    // (A cheap scan first: most documents do not anchor.)
    let mut stack = vec![root];
    let mut any = false;
    while let Some(id) = stack.pop() {
        let b = tree.get(id);
        if interesting(&b.style, &initial) {
            any = true;
            break;
        }
        stack.extend(b.children.iter().copied());
    }
    if !any {
        return None;
    }
    let mut index = AnchorIndex::default();
    let mut ids: HashMap<String, Key> = HashMap::new();
    let mut positioned: Vec<(BoxId, Key)> = Vec::new();
    // Pre-order walk; `scopes` holds the boxes with `anchor-scope` on the
    // current path.
    enum Step {
        Enter(BoxId),
        Exit(BoxId),
    }
    let mut steps = vec![Step::Enter(root)];
    let mut scopes: Vec<BoxId> = Vec::new();
    let mut counter = 0u32;
    while let Some(step) = steps.pop() {
        match step {
            Step::Exit(id) => {
                if let Some(o) = index.order.get_mut(&id) {
                    o.1 = counter - 1;
                }
                if scopes.last() == Some(&id) {
                    scopes.pop();
                }
            }
            Step::Enter(id) => {
                let b = tree.get(id);
                index.order.insert(id, (counter, counter));
                counter += 1;
                let element = b.node.filter(|_| !matches!(b.kind, BoxKind::Text(_)));
                if let Some(node) = element {
                    let key = (node, b.pseudo);
                    index.boxes.entry(key).or_insert(id);
                    if b.pseudo.is_none()
                        && let Some(i) = dom.get_attribute(node, "id")
                        && !i.is_empty()
                    {
                        ids.entry(i.to_owned()).or_insert(key);
                    }
                    let a = &b.style.anchor;
                    if a.scope != AnchorScope::None {
                        scopes.push(id);
                    }
                    for name in a.names.iter() {
                        let scope = scopes.iter().rev().copied().find(|&s| {
                            match &tree.get(s).style.anchor.scope {
                                AnchorScope::All => true,
                                AnchorScope::Names(n) => n.contains(name),
                                AnchorScope::None => false,
                            }
                        });
                        let list = index.names.entry(name.clone()).or_default();
                        if list.last().is_none_or(|c| c.key != key) {
                            let tree = dom.containing_shadow_root(node);
                            list.push(Candidate {
                                key,
                                id,
                                scope,
                                tree,
                            });
                        }
                    }
                    if is_abspos(&b.style) && interesting(&b.style, &initial) {
                        positioned.push((id, key));
                    }
                }
                steps.push(Step::Exit(id));
                for &c in b.children.iter().rev() {
                    steps.push(Step::Enter(c));
                }
            }
        }
    }
    // Implicit anchors (§2.1): a pseudo-element's originating element, a
    // popover's invoker, the element named by the `anchor` attribute.
    for &(id, (node, _)) in &positioned {
        let mut chain = Vec::new();
        let mut scope = dom.containing_shadow_root(node);
        while let Some(root) = scope
            && chain.len() < 64
        {
            chain.push(Some(root));
            scope = dom
                .shadow_host(root)
                .and_then(|h| dom.containing_shadow_root(h));
        }
        chain.push(None);
        index.sees.insert(id, chain);
    }
    for (id, (node, pseudo)) in positioned {
        let anchor = if pseudo.is_some() {
            Some((node, None))
        } else if let Some(inv) = dom.popover_invoker(node) {
            Some((inv, None))
        } else {
            dom.get_attribute(node, "anchor")
                .and_then(|i| ids.get(i).copied())
        };
        if let Some(a) = anchor {
            index.implicit.insert(id, a);
        }
    }
    Some(index)
}

impl AnchorIndex {
    /// Whether box `a` is `b` or inside it.
    fn within(&self, a: BoxId, b: BoxId) -> bool {
        match (self.order.get(&a), self.order.get(&b)) {
            (Some(x), Some(y)) => x.0 >= y.0 && x.0 <= y.1,
            _ => false,
        }
    }
}

/// The anchor boxes a positioned box can use, relative to its containing
/// block's border box.
#[derive(Debug, Default)]
pub(crate) struct AnchorEnv {
    rects: HashMap<Arc<str>, Found>,
    implicit: Option<Found>,
    /// The containing block is the viewport.
    viewport: bool,
}

/// An anchor box: its border box, whether it is visible (not clipped
/// away by an ancestor), the scroll containers around it (below the
/// containing block) and whether it is in a fixed box placed in the
/// viewport.
#[derive(Debug, Clone)]
struct Found {
    rect: Rect,
    visible: bool,
    scrollers: Arc<[NodeId]>,
    in_fixed: bool,
}

impl AnchorEnv {
    /// The default anchor for `position-anchor: pa` (`normal`: the
    /// implicit anchor with a `position-area`, else none).
    fn default_anchor(&self, pa: &PositionAnchor, area: bool) -> Option<Found> {
        match pa {
            PositionAnchor::Name(n) => self.rects.get(n).cloned(),
            PositionAnchor::None => None,
            PositionAnchor::Normal if !area => None,
            _ => self.implicit.clone(),
        }
    }
}

fn names_in(c: &AnchorCalc, out: &mut Vec<Arc<str>>) {
    match c {
        AnchorCalc::Leaf(_) | AnchorCalc::Number(_) => {}
        AnchorCalc::Sum(v) | AnchorCalc::Product(v) | AnchorCalc::Min(v) | AnchorCalc::Max(v) => {
            v.iter().for_each(|x| names_in(x, out));
        }
        AnchorCalc::Invert(v) => names_in(v, out),
        AnchorCalc::Clamp(v) => v.iter().for_each(|x| names_in(x, out)),
        AnchorCalc::Anchor(a) => {
            if let Some(n) = &a.name {
                out.push(n.clone());
            }
            if let Some(f) = &a.fallback {
                names_in(f, out);
            }
        }
    }
}

/// Whether box `id` needs anchor positioning.
pub(crate) fn wants(ctx: &LayoutContext<'_>, id: BoxId) -> bool {
    ctx.anchors.is_some() && {
        let s = &ctx.tree.get(id).style;
        is_abspos(s) && interesting(s, &rustomium_style::anchor::initial())
    }
}

/// The anchors box `id` can use, found in `cb_frag` (its containing
/// block's fragment, holding everything laid out before it). `None` when
/// the box does not anchor.
pub(crate) fn env(ctx: &LayoutContext<'_>, id: BoxId, cb_frag: &BoxFragment) -> Option<AnchorEnv> {
    if !wants(ctx, id) {
        return None;
    }
    let index = ctx.anchors.as_ref()?;
    let style = &ctx.tree.get(id).style;
    let mut names = Vec::new();
    let mut add = |s: &ComputedValues| {
        for e in s.anchor.exprs.iter().flatten() {
            names_in(e, &mut names);
        }
        if let PositionAnchor::Name(n) = &s.anchor.position_anchor {
            names.push(n.clone());
        }
    };
    add(style);
    for s in style.anchor.try_styles.iter().flatten() {
        add(s);
    }
    names.sort();
    names.dedup();
    // Candidates in scope that are not inside the positioned box.
    let sees = index.sees.get(&id);
    let usable = |c: &Candidate| {
        c.scope.is_none_or(|s| index.within(id, s))
            && !index.within(c.id, id)
            && sees.is_none_or(|v| v.contains(&c.tree))
    };
    let mut wanted: HashSet<Key> = HashSet::new();
    let mut lists: Vec<(Arc<str>, Vec<Key>)> = Vec::new();
    for n in names {
        let keys: Vec<Key> = index
            .names
            .get(&n)
            .map(|l| l.iter().filter(|c| usable(c)).map(|c| c.key).collect())
            .unwrap_or_default();
        wanted.extend(keys.iter().copied());
        lists.push((n, keys));
    }
    let implicit = index
        .implicit
        .get(&id)
        .copied()
        .filter(|k| index.boxes.get(k).is_some_and(|&b| !index.within(b, id)));
    if let Some(k) = implicit {
        wanted.insert(k);
    }
    let mut found: HashMap<Key, Found> = HashMap::new();
    let viewport = cb_frag.kind == crate::fragment::BoxFragmentKind::Viewport;
    if !wanted.is_empty() {
        let mut walk = Walk {
            wanted: &wanted,
            out: &mut found,
            scrollers: Vec::new(),
            viewport,
        };
        let multicol = cb_frag.style.multicol.is_multicol();
        walk.collect(&cb_frag.children, Point::ZERO, None, false, multicol, 0);
    }
    let mut env = AnchorEnv {
        viewport,
        ..AnchorEnv::default()
    };
    for (n, keys) in lists {
        // The last acceptable one in tree order.
        if let Some(f) = keys.iter().rev().find_map(|k| found.get(k)) {
            env.rects.insert(n, f.clone());
        }
    }
    env.implicit = implicit.and_then(|k| found.get(&k).cloned());
    Some(env)
}

/// A walk collecting the anchor boxes of a containing block.
struct Walk<'w> {
    wanted: &'w HashSet<Key>,
    out: &'w mut HashMap<Key, Found>,
    /// The scroll containers around the current box.
    scrollers: Vec<NodeId>,
    viewport: bool,
}

impl Walk<'_> {
    /// Collects the border boxes of the wanted elements under `list` (at
    /// `offset`), with `clip` the clip of their clipping ancestors and
    /// `fixed` whether they are in a fixed box placed in the viewport.
    /// `multicol`: whether a multi-column container is around them in the
    /// walk (a column spanner's containing block is its multi-column
    /// container, so the spanners of one around the containing block are
    /// not in its subtree).
    fn collect(
        &mut self,
        list: &crate::FragmentList,
        offset: Point,
        clip: Option<Rect>,
        fixed: bool,
        multicol: bool,
        depth: usize,
    ) {
        if depth > 512 {
            return;
        }
        for c in list.iter() {
            match c {
                Fragment::Box(b) => {
                    if !multicol
                        && b.style.multicol.span == rustomium_style::multicol::ColumnSpan::All
                    {
                        continue;
                    }
                    let multicol = multicol || b.style.multicol.is_multicol();
                    let r = b.rect.translate(offset.x, offset.y);
                    let fixed = fixed
                        || (depth == 0 && self.viewport && b.style.position == Position::Fixed);
                    if let Some(n) = b.node {
                        let key = (n, b.pseudo);
                        if self.wanted.contains(&key) {
                            let visible = clip.is_none_or(|c| {
                                r.x <= c.right()
                                    && r.right() >= c.x
                                    && r.y <= c.bottom()
                                    && r.bottom() >= c.y
                            });
                            let scrollers: Arc<[NodeId]> = Arc::from(self.scrollers.as_slice());
                            self.out
                                .entry(key)
                                .and_modify(|f| {
                                    f.rect = f.rect.union(&r);
                                    f.visible |= visible;
                                })
                                .or_insert(Found {
                                    rect: r,
                                    visible,
                                    scrollers,
                                    in_fixed: fixed,
                                });
                        }
                    }
                    let clip = if b.clips_overflow() {
                        let p = b.padding_rect().translate(offset.x, offset.y);
                        Some(clip.map_or(p, |c| c.intersect(&p)))
                    } else {
                        clip
                    };
                    let scroller = crate::scroll::is_scroll_container(b);
                    if scroller {
                        self.scrollers
                            .push(b.node.expect("scroll containers have a node"));
                    }
                    self.collect(&b.children, r.origin(), clip, fixed, multicol, depth + 1);
                    if scroller {
                        self.scrollers.pop();
                    }
                }
                Fragment::Line(l) => {
                    let r = l.rect.translate(offset.x, offset.y);
                    self.collect(&l.children, r.origin(), clip, fixed, multicol, depth + 1);
                }
                Fragment::Text(_) => {}
            }
        }
    }
}

// ------------------------------------------------------------- tactics

/// A flip of the physical axes (an orthogonal matrix acting on vectors,
/// `y` pointing down).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Mat {
    xx: i8,
    xy: i8,
    yx: i8,
    yy: i8,
}

impl Mat {
    const ID: Mat = Mat {
        xx: 1,
        xy: 0,
        yx: 0,
        yy: 1,
    };
    const FLIP_X: Mat = Mat {
        xx: -1,
        xy: 0,
        yx: 0,
        yy: 1,
    };
    const FLIP_Y: Mat = Mat {
        xx: 1,
        xy: 0,
        yx: 0,
        yy: -1,
    };

    /// `next` after `self`.
    fn then(self, n: Mat) -> Mat {
        Mat {
            xx: n.xx * self.xx + n.xy * self.yx,
            xy: n.xx * self.xy + n.xy * self.yy,
            yx: n.yx * self.xx + n.yy * self.yx,
            yy: n.yx * self.xy + n.yy * self.yy,
        }
    }

    fn inverse(self) -> Mat {
        Mat {
            xx: self.xx,
            xy: self.yx,
            yx: self.xy,
            yy: self.yy,
        }
    }

    /// Whether the axes trade places.
    fn swaps(self) -> bool {
        self.xx == 0
    }

    /// Where the `x` axis (`true`) or the `y` axis goes: (`x`?, reversed?).
    fn axis(self, x: bool) -> (bool, bool) {
        if x {
            if self.xx != 0 {
                (true, self.xx < 0)
            } else {
                (false, self.yx < 0)
            }
        } else if self.xy != 0 {
            (true, self.xy < 0)
        } else {
            (false, self.yy < 0)
        }
    }

    /// The side (0 top, 1 right, 2 bottom, 3 left) side `s` goes to.
    fn side(self, s: usize) -> usize {
        let x = s == 1 || s == 3;
        let high = s == 1 || s == 2;
        let (nx, rev) = self.axis(x);
        let high = high != rev;
        match (nx, high) {
            (false, false) => 0,
            (true, true) => 1,
            (false, true) => 2,
            (true, false) => 3,
        }
    }
}

/// Writing-mode geometry in physical terms.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Wm {
    /// The block axis is the horizontal one.
    block_x: bool,
    /// The block-start side is the left / top one.
    block_low: bool,
    /// The inline-start side is the left / top one.
    inline_low: bool,
}

impl Wm {
    /// From the physical sides of the flow-relative top, right, bottom and
    /// left (see `writing_mode::Class::sides`) and the direction.
    fn from_sides(sides: [usize; 4], rtl: bool) -> Wm {
        let is = if rtl { sides[1] } else { sides[3] };
        Wm {
            block_x: sides[0] % 2 == 1,
            block_low: sides[0] == 0 || sides[0] == 3,
            inline_low: is == 0 || is == 3,
        }
    }

    fn of(s: &ComputedValues) -> Wm {
        let class = crate::writing_mode::Class::of(s.writing_mode);
        Wm::from_sides(class.sides(), s.direction == Direction::Rtl)
    }

    /// Whether the start side of axis `x` (else `y`) is its low side.
    fn start_low(self, x: bool) -> bool {
        if x == self.block_x {
            self.block_low
        } else {
            self.inline_low
        }
    }
}

/// The unit vector of side `s` (0 top, 1 right, 2 bottom, 3 left).
fn side_vec(s: usize) -> (i8, i8) {
    match s {
        0 => (0, -1),
        1 => (1, 0),
        2 => (0, 1),
        _ => (-1, 0),
    }
}

/// The matrix taking physical vectors into the space of `sides` (the
/// space a transposed box is laid out in).
fn frame_matrix(sides: [usize; 4]) -> Mat {
    let to = |p: usize| side_vec(sides.iter().position(|&s| s == p).unwrap_or(p));
    let (r, b) = (to(1), to(2));
    Mat {
        xx: r.0,
        yx: r.1,
        xy: b.0,
        yy: b.1,
    }
}

/// The matrix of a list of try tactics for a box of writing mode `wm`
/// (physical).
fn tactics_matrix(t: impl Iterator<Item = TryTactic>, wm: Wm) -> Mat {
    let flip = |x: bool| if x { Mat::FLIP_X } else { Mat::FLIP_Y };
    let mut m = Mat::ID;
    for t in t {
        let n = match t {
            TryTactic::FlipBlock => flip(wm.block_x),
            TryTactic::FlipInline => flip(!wm.block_x),
            TryTactic::FlipX => Mat::FLIP_X,
            TryTactic::FlipY => Mat::FLIP_Y,
            TryTactic::FlipStart => {
                // The reflection trading the block-start and inline-start
                // sides.
                let sign = |low: bool| if low { -1 } else { 1 };
                let bs = if wm.block_x {
                    (sign(wm.block_low), 0)
                } else {
                    (0, sign(wm.block_low))
                };
                let is = if wm.block_x {
                    (0, sign(wm.inline_low))
                } else {
                    (sign(wm.inline_low), 0)
                };
                let k = is.0 * bs.1 + bs.0 * is.1;
                Mat {
                    xx: 0,
                    xy: k,
                    yx: k,
                    yy: 0,
                }
            }
        };
        m = m.then(n);
    }
    m
}

/// The self-alignment of `src` that lands on axis `x` (`justify-self`) or
/// `y` after tactics `m`: start / end keywords name the side the source
/// keyword's side goes to (CSS Anchor Positioning 1 §5.4.1).
fn map_alignment(src: &ComputedValues, m: Mat, x: bool, cb_rtl: bool, rtl: bool) -> Alignment {
    use AlignKeyword as K;
    let (src_x, rev) = m.inverse().axis(x);
    let mut al = if src_x {
        src.justify_self
    } else {
        src.align_self
    };
    // Whether the start side of an axis is its low (left / top) side.
    let low_start = |axis_x: bool, r: bool| !(axis_x && r);
    // The keyword's side: low?
    let low = match al.keyword {
        K::Start | K::FlexStart => low_start(src_x, cb_rtl),
        K::End | K::FlexEnd => !low_start(src_x, cb_rtl),
        K::SelfStart => low_start(src_x, rtl),
        K::SelfEnd => !low_start(src_x, rtl),
        K::Left => true,
        K::Right => false,
        _ => return al,
    };
    let low = low != rev;
    al.keyword = match al.keyword {
        K::Start | K::End | K::FlexStart | K::FlexEnd => {
            if low == low_start(x, cb_rtl) {
                K::Start
            } else {
                K::End
            }
        }
        K::SelfStart | K::SelfEnd => {
            if low == low_start(x, rtl) {
                K::SelfStart
            } else {
                K::SelfEnd
            }
        }
        _ if x => {
            if low {
                K::Left
            } else {
                K::Right
            }
        }
        _ => {
            if low {
                K::Start
            } else {
                K::End
            }
        }
    };
    al
}

// --------------------------------------------------------------- options

/// What the anchor functions of one property refer to.
struct Eval<'e> {
    env: &'e AnchorEnv,
    default: Option<Found>,
    /// Physical (source) to layout space (tactics, then the frame).
    m: Mat,
    cb: Rect,
    cb_wm: Wm,
    wm: Wm,
}

impl Eval<'_> {
    /// The value of `a` in a property of physical inset side `inset` (for
    /// `anchor()`) or physical axis `x`, in the layout space.
    fn anchor(&self, a: &ComputedAnchor, inset: Option<usize>, x: bool) -> Option<f32> {
        let r = match &a.name {
            Some(n) => self.env.rects.get(n).map(|f| f.rect),
            None => self.default.as_ref().map(|f| f.rect),
        }?;
        match a.query {
            AnchorQuery::Side(side) => {
                let s = inset?;
                let t = side_fraction(side, s, self.cb_wm, self.wm)?;
                let (nx, rev) = self.m.axis(x);
                let t = if rev { 1.0 - t } else { t };
                let d = self.m.side(s);
                let coord = if nx {
                    r.x + t * r.width
                } else {
                    r.y + t * r.height
                };
                Some(match d {
                    0 => coord - self.cb.y,
                    1 => self.cb.right() - coord,
                    2 => self.cb.bottom() - coord,
                    _ => coord - self.cb.x,
                })
            }
            AnchorQuery::Size(kind) => {
                let ax = match kind {
                    AnchorSizeKind::Implicit => x,
                    AnchorSizeKind::Width => true,
                    AnchorSizeKind::Height => false,
                    AnchorSizeKind::Block => self.cb_wm.block_x,
                    AnchorSizeKind::Inline => !self.cb_wm.block_x,
                    AnchorSizeKind::SelfBlock => self.wm.block_x,
                    AnchorSizeKind::SelfInline => !self.wm.block_x,
                };
                // (Into the layout space: swapped axes swap the sizes.)
                let ax = ax != self.m.swaps();
                Some(if ax { r.width } else { r.height })
            }
        }
    }

    fn eval(&self, c: &AnchorCalc, basis: f32, inset: Option<usize>, x: bool) -> Option<f32> {
        c.eval(basis, &mut |a| self.anchor(a, inset, x))
    }
}

/// Where `side` is along the axis of physical inset `s` (0 = left / top,
/// 1 = right / bottom); `None` when it does not apply to that axis.
fn side_fraction(side: AnchorSide, s: usize, cb: Wm, own: Wm) -> Option<f32> {
    let x = s == 1 || s == 3;
    let start = |w: Wm| if w.start_low(x) { 0.0 } else { 1.0 };
    Some(match side {
        AnchorSide::Left => return x.then_some(0.0),
        AnchorSide::Right => return x.then_some(1.0),
        AnchorSide::Top => return (!x).then_some(0.0),
        AnchorSide::Bottom => return (!x).then_some(1.0),
        AnchorSide::Start => start(cb),
        AnchorSide::End => 1.0 - start(cb),
        AnchorSide::SelfStart => start(own),
        AnchorSide::SelfEnd => 1.0 - start(own),
        AnchorSide::Inside => {
            if s == 0 || s == 3 {
                0.0
            } else {
                1.0
            }
        }
        AnchorSide::Outside => {
            if s == 0 || s == 3 {
                1.0
            } else {
                0.0
            }
        }
        AnchorSide::Center => 0.5,
        AnchorSide::Percent { value, .. } => {
            let p = value / 100.0;
            if start(cb) == 0.0 { p } else { 1.0 - p }
        }
    })
}

/// The physical tiles (0..=2 along each axis, left / top first) of a
/// `position-area`.
fn area_tiles(area: PositionArea, cb: Wm, own: Wm) -> Option<[(u8, u8); 2]> {
    use rustomium_style::anchor::AreaKeyword;
    let (a, b) = area.0?;
    let tiles = |span: AreaSpan, reversed: bool| {
        let (lo, hi) = match span {
            AreaSpan::Start => (0, 0),
            AreaSpan::End => (2, 2),
            AreaSpan::SpanStart => (0, 1),
            AreaSpan::SpanEnd => (1, 2),
            AreaSpan::Center => (1, 1),
            AreaSpan::SpanAll => (0, 2),
        };
        if reversed { (2 - hi, 2 - lo) } else { (lo, hi) }
    };
    let wm_of = |k: AreaKeyword| {
        if k.reference() == AreaRef::Own {
            own
        } else {
            cb
        }
    };
    // (axis x?, start on the high side?) of a keyword; `None`: neutral
    // or either axis.
    let axis_of = |k: AreaKeyword| -> Option<(bool, bool)> {
        let xy = |x: bool| match k.reference() {
            AreaRef::Physical => false,
            _ => !wm_of(k).start_low(x),
        };
        let w = wm_of(k);
        match k.axis() {
            AreaAxis::X => Some((true, xy(true))),
            AreaAxis::Y => Some((false, xy(false))),
            AreaAxis::Block | AreaAxis::SelfBlock => Some((w.block_x, !w.block_low)),
            AreaAxis::Inline | AreaAxis::SelfInline => Some((!w.block_x, !w.inline_low)),
            _ => None,
        }
    };
    let rev_on = |k: AreaKeyword, x: bool| !wm_of(k).start_low(x);
    let mut out: [Option<(u8, u8)>; 2] = [None, None];
    let mut put = |k: AreaKeyword, x: bool, rev: bool| {
        out[usize::from(!x)] = Some(tiles(k.span(), rev));
    };
    match b {
        None => match axis_of(a) {
            Some((x, r)) => {
                put(a, x, r);
                out[usize::from(x)] = Some((0, 2));
            }
            None => {
                // `start` = `start start`; `center` = `center center`.
                put(a, true, rev_on(a, true));
                put(a, false, rev_on(a, false));
            }
        },
        Some(b) => match (axis_of(a), axis_of(b)) {
            (Some((xa, ra)), Some((xb, rb))) => {
                put(a, xa, ra);
                put(b, xb, rb);
            }
            (Some((xa, ra)), None) => {
                put(a, xa, ra);
                put(b, !xa, rev_on(b, !xa));
            }
            (None, Some((xb, rb))) => {
                put(b, xb, rb);
                put(a, !xb, rev_on(a, !xb));
            }
            (None, None) => {
                // Both logical: the block axis first.
                let bx = wm_of(a).block_x;
                put(a, bx, rev_on(a, bx));
                put(b, !bx, rev_on(b, !bx));
            }
        },
    }
    Some([out[0]?, out[1]?])
}

/// One position option ready to lay out.
struct Prepared {
    style: Arc<ComputedValues>,
    cb: Rect,
    /// The inset-modified containing block (for the fit check and
    /// `position-try-order`).
    imcb: Rect,
    default_anchor: Option<Found>,
    /// Axes centered on the anchor: the inset-modified containing block,
    /// the containing block (start, end, cb start, cb end) and the anchor's
    /// center.
    recenter: [Option<Recenter>; 2],
    /// The physical axes (x, y) positioned against an anchor, which follow
    /// its scrolling (CSS Anchor Positioning 1 §3.3).
    axes: [bool; 2],
}

/// Whether `e` has an anchor function referring to the default anchor `d`.
fn refers_to(e: &AnchorCalc, env: &AnchorEnv, d: &Found) -> bool {
    match e {
        AnchorCalc::Leaf(_) | AnchorCalc::Number(_) => false,
        AnchorCalc::Sum(v) | AnchorCalc::Product(v) | AnchorCalc::Min(v) | AnchorCalc::Max(v) => {
            v.iter().any(|x| refers_to(x, env, d))
        }
        AnchorCalc::Invert(x) => refers_to(x, env, d),
        AnchorCalc::Clamp(v) => v.iter().any(|x| refers_to(x, env, d)),
        AnchorCalc::Anchor(f) => match &f.name {
            None => true,
            Some(n) => env
                .rects
                .get(n)
                .is_some_and(|o| o.rect == d.rect && Arc::ptr_eq(&o.scrollers, &d.scrollers)),
        },
    }
}

/// An axis centered on the anchor: the inset-modified containing block's
/// start and end, the containing block's start and end, and the anchor's
/// center.
type Recenter = (f32, f32, f32, f32, f32);

/// A placed option: its fragment and pending boxes, whether it fits, its
/// default anchor and the axes positioned against it.
type Placed = (BoxFragment, Vec<PendingAbs>, bool, Option<Found>, [bool; 2]);

/// The geometry a position option is laid out in.
#[derive(Clone, Copy)]
struct Space {
    /// Physical to layout space.
    frame: Mat,
    /// The containing block's writing mode.
    cb_wm: Wm,
    cb: Rect,
    cb_rtl: bool,
}

/// Applies tactics `m` (physical) and `area` to the option `phys` (its
/// physical computed values; `frame`: as laid out) in `space`.
fn prepare(
    phys: &ComputedValues,
    frame: &ComputedValues,
    m: Mat,
    area_override: Option<PositionArea>,
    space: Space,
    env: &AnchorEnv,
) -> Prepared {
    let src = phys;
    let cb = space.cb;
    let own_wm = Wm::of(src);
    let a = &src.anchor;
    let area = area_override.unwrap_or(a.area);
    let default_anchor = env.default_anchor(&a.position_anchor, !area.is_none());
    // Physical source to layout space.
    let t = m.then(space.frame);
    let inv = t.inverse();
    let mut st = frame.clone();
    st.anchor = rustomium_style::anchor::initial();
    let ev = |cb: Rect| Eval {
        env,
        default: default_anchor.clone(),
        m: t,
        cb,
        cb_wm: space.cb_wm,
        wm: own_wm,
    };
    // Self-alignment is flow-relative (in the layout space already): the
    // tactics seen from there.
    let fm = space.frame.inverse().then(m).then(space.frame);
    let rtl = frame.direction == Direction::Rtl;
    st.justify_self = map_alignment(frame, fm, true, space.cb_rtl, rtl);
    st.align_self = map_alignment(frame, fm, false, space.cb_rtl, rtl);
    // `position-area`: the containing block becomes the area.
    let mut cb_used = cb;
    let mut area_on = false;
    if let (Some(tiles), Some(d)) = (area_tiles(area, space.cb_wm, own_wm), &default_anchor) {
        area_on = true;
        let r = d.rect;
        let mut out = [(0u8, 2u8); 2];
        for (dest_x, slot) in [(true, 0usize), (false, 1usize)] {
            // The source axis that lands on `dest_x`.
            let (src_x, rev) = inv.axis(dest_x);
            let (lo, hi) = tiles[usize::from(!src_x)];
            out[slot] = if rev { (2 - hi, 2 - lo) } else { (lo, hi) };
        }
        let lines_x = [cb.x, r.x, r.right(), cb.right()];
        let lines_y = [cb.y, r.y, r.bottom(), cb.bottom()];
        let span = |lines: [f32; 4], (lo, hi): (u8, u8)| {
            let s = lines[lo as usize];
            let e = lines[hi as usize + 1];
            (s, (e - s).max(0.0))
        };
        let (x, w) = span(lines_x, out[0]);
        let (y, h) = span(lines_y, out[1]);
        cb_used = Rect::new(x, y, w, h);
        // `normal` aligns toward the anchor (§3.1.1).
        let default = |(lo, hi): (u8, u8), justify: bool| {
            use AlignKeyword as K;
            match (lo, hi) {
                (0, 2) => K::AnchorCenter,
                (1, 1) => K::Center,
                (0, _) => {
                    if justify {
                        K::Right
                    } else {
                        K::End
                    }
                }
                _ => {
                    if justify {
                        K::Left
                    } else {
                        K::Start
                    }
                }
            }
        };
        if matches!(
            st.justify_self.keyword,
            AlignKeyword::Normal | AlignKeyword::Auto
        ) {
            st.justify_self.keyword = default(out[0], true);
        }
        if matches!(
            st.align_self.keyword,
            AlignKeyword::Normal | AlignKeyword::Auto
        ) {
            st.align_self.keyword = default(out[1], false);
        }
    }
    // Insets.
    let e = ev(cb_used);
    for d in 0..4 {
        let s = inv.side(d);
        let x = d == 1 || d == 3;
        let basis = if x { cb_used.width } else { cb_used.height };
        let v = match a.exprs[s].as_deref() {
            Some(c) => match e.eval(c, basis, Some(s), s == 1 || s == 3) {
                Some(px) => LengthPercentageAuto::LengthPercentage(LengthPercentage::px(px)),
                None => LengthPercentageAuto::Auto,
            },
            None => side_get(&src.inset, s),
        };
        // (Within a `position-area`, `auto` insets are 0.)
        let v = match v {
            LengthPercentageAuto::Auto if area_on => {
                LengthPercentageAuto::LengthPercentage(LengthPercentage::px(0.0))
            }
            v => v,
        };
        side_set(&mut st.inset, d, v);
        // Margins (percentages refer to the width).
        let mv = match a.exprs[AnchorProp::MarginTop as usize + s].as_deref() {
            Some(c) => LengthPercentageAuto::LengthPercentage(LengthPercentage::px(
                e.eval(c, cb_used.width, None, s == 1 || s == 3)
                    .unwrap_or(0.0),
            )),
            None => side_get(&src.margin, s),
        };
        side_set(&mut st.margin, d, mv);
    }
    // Sizes.
    let size =
        |p: AnchorProp, plain: Size, x: bool, basis: f32| match a.exprs[p as usize].as_deref() {
            Some(c) => match e.eval(c, basis, None, x) {
                Some(px) => Size::LengthPercentage(LengthPercentage::px(px.max(0.0))),
                None => Size::Auto,
            },
            None => plain,
        };
    let max =
        |p: AnchorProp, plain: MaxSize, x: bool, basis: f32| match a.exprs[p as usize].as_deref() {
            Some(c) => match e.eval(c, basis, None, x) {
                Some(px) => MaxSize::LengthPercentage(LengthPercentage::px(px.max(0.0))),
                None => MaxSize::None,
            },
            None => plain,
        };
    // (Destination width from the source width, or height when swapped.)
    let sw = !t.swaps();
    let (bw, bh) = (cb_used.width, cb_used.height);
    fn pick_of<T>(sw: bool, w: T, h: T) -> T {
        if sw { w } else { h }
    }
    st.width = pick_of(
        sw,
        size(AnchorProp::Width, src.width, true, bw),
        size(AnchorProp::Height, src.height, false, bw),
    );
    st.height = pick_of(
        sw,
        size(AnchorProp::Height, src.height, false, bh),
        size(AnchorProp::Width, src.width, true, bh),
    );
    st.min_width = pick_of(
        sw,
        size(AnchorProp::MinWidth, src.min_width, true, bw),
        size(AnchorProp::MinHeight, src.min_height, false, bw),
    );
    st.min_height = pick_of(
        sw,
        size(AnchorProp::MinHeight, src.min_height, false, bh),
        size(AnchorProp::MinWidth, src.min_width, true, bh),
    );
    st.max_width = pick_of(
        sw,
        max(AnchorProp::MaxWidth, src.max_width, true, bw),
        max(AnchorProp::MaxHeight, src.max_height, false, bw),
    );
    st.max_height = pick_of(
        sw,
        max(AnchorProp::MaxHeight, src.max_height, false, bh),
        max(AnchorProp::MaxWidth, src.max_width, true, bh),
    );
    if !sw {
        std::mem::swap(&mut st.width_stretch, &mut st.height_stretch);
    }
    // The inset-modified containing block (`auto` insets are 0).
    let px = |v: LengthPercentageAuto, basis: f32| crate::sizing::lpa(v, basis).unwrap_or(0.0);
    let (t, r, b, l) = (
        px(st.inset.top, cb_used.height),
        px(st.inset.right, cb_used.width),
        px(st.inset.bottom, cb_used.height),
        px(st.inset.left, cb_used.width),
    );
    let imcb = Rect::new(
        cb_used.x + l,
        cb_used.y + t,
        cb_used.width - l - r,
        cb_used.height - t - b,
    );
    // `anchor-center` (§4.1): the inset-modified containing block shrinks
    // to be centered on the anchor.
    // `anchor-center` (§4.1): `auto` insets are 0, and the box is
    // centered on the anchor (see `recentered`).
    let mut recenter = [None; 2];
    if let Some(d) = &default_anchor {
        let zero = LengthPercentageAuto::LengthPercentage(LengthPercentage::px(0.0));
        let or_zero = |v: LengthPercentageAuto| match v {
            LengthPercentageAuto::Auto => zero,
            v => v,
        };
        if st.justify_self.keyword == AlignKeyword::AnchorCenter {
            let c = d.rect.x + d.rect.width / 2.0;
            recenter[0] = Some((imcb.x, imcb.right(), cb_used.x, cb_used.right(), c));
            st.inset.left = or_zero(st.inset.left);
            st.inset.right = or_zero(st.inset.right);
            st.justify_self.keyword = AlignKeyword::Center;
        }
        if st.align_self.keyword == AlignKeyword::AnchorCenter {
            let c = d.rect.y + d.rect.height / 2.0;
            recenter[1] = Some((imcb.y, imcb.bottom(), cb_used.y, cb_used.bottom(), c));
            st.inset.top = or_zero(st.inset.top);
            st.inset.bottom = or_zero(st.inset.bottom);
            st.align_self.keyword = AlignKeyword::Center;
        }
    }
    // The axes positioned against an anchor (physical, before tactics).
    let used = |ps: &[AnchorProp]| {
        default_anchor.as_ref().is_some_and(|d| {
            ps.iter().any(|p| {
                a.exprs[*p as usize]
                    .as_ref()
                    .is_some_and(|e| refers_to(e, env, d))
            })
        })
    };
    let mut axes = [
        used(&[
            AnchorProp::Left,
            AnchorProp::Right,
            AnchorProp::Width,
            AnchorProp::MinWidth,
            AnchorProp::MaxWidth,
            AnchorProp::MarginLeft,
            AnchorProp::MarginRight,
        ]),
        used(&[
            AnchorProp::Top,
            AnchorProp::Bottom,
            AnchorProp::Height,
            AnchorProp::MinHeight,
            AnchorProp::MaxHeight,
            AnchorProp::MarginTop,
            AnchorProp::MarginBottom,
        ]),
    ];
    if m.xy != 0 {
        axes.swap(0, 1);
    }
    let centered = if space.frame.xy != 0 {
        [recenter[1].is_some(), recenter[0].is_some()]
    } else {
        [recenter[0].is_some(), recenter[1].is_some()]
    };
    let any_area = !area.is_none() && default_anchor.is_some();
    let axes = [
        axes[0] || centered[0] || any_area,
        axes[1] || centered[1] || any_area,
    ];
    Prepared {
        axes,
        style: Arc::new(st),
        cb: cb_used,
        imcb,
        default_anchor,
        recenter,
    }
}

fn side_get<T: Copy>(s: &rustomium_style::computed::Sides<T>, i: usize) -> T {
    match i {
        0 => s.top,
        1 => s.right,
        2 => s.bottom,
        _ => s.left,
    }
}

fn side_set<T>(s: &mut rustomium_style::computed::Sides<T>, i: usize, v: T) {
    match i {
        0 => s.top = v,
        1 => s.right = v,
        2 => s.bottom = v,
        _ => s.left = v,
    }
}

/// Whether the margin box of `f` stays inside `imcb`.
fn fits(f: &BoxFragment, imcb: Rect) -> bool {
    const EPS: f32 = 0.01;
    let x0 = f.rect.x - f.margin.left;
    let y0 = f.rect.y - f.margin.top;
    let x1 = f.rect.right() + f.margin.right;
    let y1 = f.rect.bottom() + f.margin.bottom;
    x0 >= imcb.x - EPS
        && y0 >= imcb.y - EPS
        && x1 <= imcb.right() + EPS
        && y1 <= imcb.bottom() + EPS
}

/// Lays out the anchor-positioned box `id` (see the module docs).
#[allow(clippy::too_many_arguments)]
pub(crate) fn layout(
    ctx: &mut LayoutContext<'_>,
    id: BoxId,
    static_pos: Point,
    static_rtl: bool,
    static_align: Option<StaticAlign>,
    cb: Rect,
    cb_rtl: bool,
    env: &AnchorEnv,
) -> (BoxFragment, Vec<PendingAbs>) {
    let base = ctx.tree.get(id).style.clone();
    // (Vertical writing modes: the tree's values are transposed into the
    // space the box is laid out in.)
    let wm = ctx.wm.clone();
    let (phys, class) = match wm.as_deref() {
        Some(w) => w.physical(&base),
        None => (base.clone(), crate::writing_mode::Class::H),
    };
    let space = Space {
        frame: frame_matrix(class.sides()),
        cb_wm: Wm::from_sides(class.sides(), cb_rtl),
        cb,
        cb_rtl,
    };
    let to_frame = |s: &Arc<ComputedValues>| {
        if class.vertical() {
            Arc::new(crate::writing_mode::transpose(s, class))
        } else {
            s.clone()
        }
    };
    let own_wm = Wm::of(&phys);
    let a = &phys.anchor;
    let mut options = vec![prepare(&phys, &base, Mat::ID, None, space, env)];
    for (i, f) in a.try_fallbacks.iter().enumerate() {
        let p = match f {
            TryFallback::Rule(name, tactics) => {
                let m = tactics_matrix(tactics.iter(), own_wm);
                match name {
                    Some(_) => match a.try_styles.get(i).and_then(Option::as_ref) {
                        Some(s) => prepare(s, &to_frame(s), m, None, space, env),
                        None => continue,
                    },
                    None => prepare(&phys, &base, m, None, space, env),
                }
            }
            TryFallback::Area(area) => prepare(&phys, &base, Mat::ID, Some(*area), space, env),
        };
        options.push(p);
    }
    if options.len() > 1 && a.try_order != TryOrder::Normal {
        // (Physical sizes from the layout space.)
        type Side = fn(&Rect) -> f32;
        let (w, h): (Side, Side) = if space.frame.swaps() {
            (|r| r.height, |r| r.width)
        } else {
            (|r| r.width, |r| r.height)
        };
        let width = match a.try_order {
            TryOrder::MostWidth => true,
            TryOrder::MostHeight => false,
            TryOrder::MostInlineSize => !own_wm.block_x,
            _ => own_wm.block_x,
        };
        let key = |p: &Prepared| if width { w(&p.imcb) } else { h(&p.imcb) };
        options.sort_by(|x, y| key(y).total_cmp(&key(x)));
    }
    let single = options.len() == 1;
    let mut first: Option<Placed> = None;
    let mut chosen = None;
    for p in &options {
        let (frag, pending) = crate::positioned::place(
            ctx,
            id,
            p.style.clone(),
            static_pos,
            static_rtl,
            static_align,
            p.cb,
            cb_rtl,
            true,
        );
        let (frag, pending) = recentered(frag, pending, p.recenter, cb_rtl);
        let ok = fits(&frag, p.imcb);
        if single || ok {
            chosen = Some((frag, pending, ok, p.default_anchor.clone(), p.axes));
            break;
        }
        if first.is_none() {
            first = Some((frag, pending, ok, p.default_anchor.clone(), p.axes));
        }
    }
    let (mut frag, pending, ok, anchor, axes) = chosen.or(first).expect("one option at least");
    // `position-visibility` (§4.2).
    let v = a.visibility;
    let hide = (v & visibility::NO_OVERFLOW != 0 && !ok)
        || (v & visibility::ANCHOR_VISIBLE != 0 && anchor.as_ref().is_some_and(|d| !d.visible))
        || (v & visibility::ANCHOR_VALID != 0 && anchor.is_none());
    if hide {
        hide_subtree(&mut frag, wm.as_deref());
    }
    // Scroll compensation (§3.3): the box follows the scrolling of its
    // default anchor's scroll containers; a fixed box placed in the
    // viewport whose anchor scrolls with the document scrolls with it.
    // (A fixed box follows the document's scrolling only when positioned
    // against the anchor in both axes: the compositor scrolls the page
    // under fixed boxes as a whole.)
    if let Some(d) = &anchor
        && axes != [false, false]
    {
        if !d.scrollers.is_empty() {
            frag.anchor_scroll = Some(Box::new(crate::fragment::AnchorScroll {
                scrollers: d.scrollers.to_vec(),
                axes,
                applied: Point::ZERO,
            }));
        }
        if env.viewport
            && !d.in_fixed
            && axes == [true, true]
            && frag.style.position == Position::Fixed
        {
            // (Physical values: `writing_mode::restore_styles` keeps them.)
            let mut st = match wm.as_deref() {
                Some(w) => (*w.physical(&frag.style).0).clone(),
                None => (*frag.style).clone(),
            };
            st.position = Position::Absolute;
            frag.style = Arc::new(st);
        }
    }
    (frag, pending)
}

/// Centers a box on its anchor, kept inside its inset-modified containing
/// block where it fits; else inside the union of it and the containing
/// block, at its start when too large even for that (CSS Align 3 §4.4,
/// CSS Position 3 §4.1).
fn recentered(
    mut f: BoxFragment,
    mut pending: Vec<PendingAbs>,
    recenter: [Option<Recenter>; 2],
    cb_rtl: bool,
) -> (BoxFragment, Vec<PendingAbs>) {
    let mut d = [0.0f32; 2];
    for (i, r) in recenter.iter().enumerate() {
        let Some((start, end, cb0, cb1, c)) = *r else {
            continue;
        };
        let (pos, size) = if i == 0 {
            (
                f.rect.x - f.margin.left,
                f.rect.width + f.margin.horizontal(),
            )
        } else {
            (f.rect.y - f.margin.top, f.rect.height + f.margin.vertical())
        };
        let centered = c - size / 2.0;
        let (lo, hi) = (start.min(cb0), end.max(cb1));
        let to = if size <= end - start {
            centered.clamp(start, end - size)
        } else if size <= hi - lo {
            centered.clamp(lo, hi - size)
        } else if i == 0 && cb_rtl {
            hi - size
        } else {
            lo
        };
        d[i] = to - pos;
    }
    if d != [0.0, 0.0] {
        f.rect = f.rect.translate(d[0], d[1]);
        crate::block::offset_pending(&mut pending, d[0], d[1]);
    }
    (f, pending)
}

/// Makes `f` and its contents invisible.
/// (Physical values in a document with vertical writing modes:
/// `writing_mode::restore_styles` keeps them.)
fn hide_subtree(f: &mut BoxFragment, wm: Option<&crate::writing_mode::WmInfo>) {
    let hidden = |s: &Arc<ComputedValues>| -> Arc<ComputedValues> {
        let s = match wm {
            Some(w) => w.physical(s).0,
            None => s.clone(),
        };
        if s.visibility == Visibility::Hidden {
            return s;
        }
        let mut c = (*s).clone();
        c.visibility = Visibility::Hidden;
        Arc::new(c)
    };
    fn walk(
        list: &mut crate::FragmentList,
        hidden: &dyn Fn(&Arc<ComputedValues>) -> Arc<ComputedValues>,
        depth: usize,
    ) {
        if depth > 512 {
            return;
        }
        for c in list {
            match c {
                Fragment::Box(b) => {
                    b.style = hidden(&b.style);
                    walk(&mut b.children, hidden, depth + 1);
                }
                Fragment::Line(l) => walk(&mut l.children, hidden, depth + 1),
                Fragment::Text(t) => t.style = hidden(&t.style),
            }
        }
    }
    f.style = hidden(&f.style);
    walk(&mut f.children, &hidden, 0);
}
