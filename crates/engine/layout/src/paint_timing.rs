//! What a frame paints, for the performance timeline: Paint Timing
//! (first paint, first contentful paint), Largest Contentful Paint and
//! Layout Instability.
//!
//! [`FragmentTree::paint_scan`] walks the fragment tree once and reports
//! the layout position of every element's box (for layout shifts) and, on
//! request, the content the frame paints inside the viewport
//! ([`PaintedItem`]s: text, replaced elements, background images and other
//! decorations, each with the part of it that is visible). The embedder
//! decides which replaced elements and images are contentful (an `<img>`
//! whose image has loaded, a `<canvas>` with a context, …).
//!
//! - <https://w3c.github.io/paint-timing/#contentful>
//! - <https://w3c.github.io/largest-contentful-paint/>
//! - <https://wicg.github.io/layout-instability/>
//!
//! Rectangles are in document coordinates, as in [`crate::observe`].

use std::sync::Arc;

use rustomium_dom::{NodeId, NodeMap, NodeSet};
use rustomium_style::computed::{BorderStyle, Position, Visibility};

use crate::fragment::{BoxFragment, BoxFragmentKind, Fragment, FragmentList, FragmentTree};
use crate::geom::{Point, Rect};
use crate::observe::accumulate_transform;
use crate::transform;

/// What a [`PaintedItem`] is.
#[derive(Debug, Clone, PartialEq)]
pub enum PaintedKind {
    /// Text (not only white space; transparent text counts). The item's node is the element
    /// that holds the text: the nearest element generating a block
    /// container around it (the Largest Contentful Paint "text element").
    Text,
    /// Text whose colour is transparent (and that has no shadow):
    /// contentful for paint timing, no largest contentful paint candidate.
    TransparentText,
    /// A replaced element (`<img>`, `<canvas>`, `<video>`, `<svg>`,
    /// form controls, frames): contentful or not as the embedder decides.
    Replaced,
    /// A `url()` background image of the element's box.
    BackgroundImage(Arc<str>),
    /// Anything else that paints: a background colour, a border, a
    /// shadow, a gradient (first paint, not contentful).
    Decoration,
}

/// Something the frame paints in the viewport (see the module docs).
#[derive(Debug, Clone, PartialEq)]
pub struct PaintedItem {
    /// The element (see [`PaintedKind::Text`] for text).
    pub node: NodeId,
    /// What it is.
    pub kind: PaintedKind,
    /// The part that is visible: transformed, clipped by the overflow
    /// clips around it and by the viewport (not empty).
    pub visible: Rect,
    /// Its whole box (content box for replaced elements, padding box for
    /// background images), transformed, not clipped.
    pub rect: Rect,
}

/// The layout position of an element's box (see [`PaintScan::boxes`]).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ShiftBox {
    /// The element.
    pub node: NodeId,
    /// Its (first) border box, untransformed: its layout position.
    pub layout: Rect,
    /// Its border box as it shows: transformed, not clipped.
    pub visual: Rect,
    /// The part of it the overflow clips around it leave (transformed;
    /// may be empty). Not clipped by the viewport: the boxes of a layout
    /// do not depend on the scroll position.
    pub visible: Rect,
}

/// The result of [`FragmentTree::paint_scan`].
#[derive(Debug, Clone, Default, PartialEq)]
pub struct PaintScan {
    /// The painted content, in painting tree order, when asked for.
    pub items: Vec<PaintedItem>,
    /// The boxes of the elements (pseudo-element boxes excluded).
    pub boxes: Vec<ShiftBox>,
    /// Elements that had a box in the scan before and have none now
    /// ([`FragmentTree::paint_scan_changes`]).
    pub gone: Vec<NodeId>,
}

/// What [`FragmentTree::paint_scan_changes`] remembers of the last scan of
/// a document.
#[derive(Debug, Default)]
pub struct ScanMemo {
    /// The elements outside the blocks below.
    top: Vec<NodeId>,
    blocks: NodeMap<ScannedBlock>,
}

/// The content of an element's block, as last scanned.
#[derive(Debug)]
struct ScannedBlock {
    /// (Holding the list keeps it as it is: lists are copy-on-write.)
    children: FragmentList,
    origin: Point,
    acc: Option<[f32; 6]>,
    clip: Rect,
    stuck: bool,
    /// The elements in it, those in the blocks inside left out.
    own: Vec<NodeId>,
}

impl ScanMemo {
    /// Forgets the last scan: the next one reports everything.
    pub fn clear(&mut self) {
        self.top.clear();
        self.blocks.clear();
    }
}

struct Enter<'a> {
    frag: &'a Fragment,
    origin: Point,
    acc: Option<[f32; 6]>,
    clip: Rect,
    /// The element whose block holds inline content here.
    owner: Option<NodeId>,
    /// Inside a fixed or sticky positioned box (no layout shifts).
    stuck: bool,
    /// The remembered block it is in (an index of [`Open::own`]).
    block: usize,
    /// Inside a multi-column container (whose columns may each hold a part
    /// of one element).
    columns: bool,
}

/// A scan that remembers blocks.
struct Open<'a> {
    memo: &'a mut ScanMemo,
    /// The blocks scanned, with the elements found in them (first: outside
    /// all blocks).
    own: Vec<(Option<NodeId>, Vec<NodeId>)>,
    /// The elements that were in the blocks scanned.
    old: Vec<NodeId>,
    /// The elements with a box found.
    present: NodeSet,
}

/// Whether a [`ScanMemo`] remembers the content of `b`, in a multi-column
/// container or not. (The lines of a block without blocks are walked with
/// what is around it.)
fn remembered(b: &BoxFragment, in_columns: bool) -> bool {
    b.kind == BoxFragmentKind::Block
        && !in_columns
        && !b.style.multicol.is_multicol()
        && b.children.iter().any(|c| matches!(c, Fragment::Box(_)))
}

fn mapped(acc: &Option<[f32; 6]>, r: Rect) -> Rect {
    match acc {
        Some(m) => transform::map_rect(m, r),
        None => r,
    }
}

fn area(r: &Rect) -> f32 {
    if r.is_empty() {
        0.0
    } else {
        r.width * r.height
    }
}

/// No clip: a rectangle around everything (finite, so that intersections
/// stay exact).
const EVERYTHING: Rect = Rect {
    x: -1e30,
    y: -1e30,
    width: 2e30,
    height: 2e30,
};

impl FragmentTree {
    /// The position of every element's box and, with a `viewport`
    /// (document coordinates), what the tree paints inside it (see the
    /// module docs). Subtrees of zero opacity and content whose
    /// `visibility` is not `visible` paint nothing; one walk of the tree.
    pub fn paint_scan(&self, viewport: Option<Rect>) -> PaintScan {
        self.scan(viewport, None)
    }

    /// [`FragmentTree::paint_scan`] without what is as it was in the last
    /// scan made with `memo`: `boxes` and `items` leave out the content of
    /// blocks that have not changed nor moved, and `gone` has the elements
    /// without a box now. `items` are what is new only if `viewport` is
    /// what it was then ([`ScanMemo::clear`] otherwise).
    pub fn paint_scan_changes(&self, viewport: Option<Rect>, memo: &mut ScanMemo) -> PaintScan {
        self.scan(viewport, Some(memo))
    }

    fn scan(&self, viewport: Option<Rect>, memo: Option<&mut ScanMemo>) -> PaintScan {
        let mut open = memo.map(|memo| Open {
            old: std::mem::take(&mut memo.top),
            memo,
            own: vec![(None, Vec::new())],
            present: NodeSet::default(),
        });
        let mut out = PaintScan::default();
        // The canvas background (the root's or the body's background).
        if let Some(viewport) = viewport
            && self.canvas_background.a > 0.0
            && let Some(root) = self.root.children.iter().find_map(|c| match c {
                Fragment::Box(b) => b.node,
                _ => None,
            })
            && area(&viewport) > 0.0
        {
            out.items.push(PaintedItem {
                node: root,
                kind: PaintedKind::Decoration,
                visible: viewport,
                rect: viewport,
            });
        }
        let mut seen_boxes = rustomium_dom::NodeSet::default();
        let mut stack: Vec<Enter<'_>> = Vec::new();
        for c in self.root.children.iter().rev() {
            stack.push(Enter {
                frag: c,
                origin: Point::ZERO,
                acc: None,
                clip: EVERYTHING,
                owner: None,
                stuck: false,
                block: 0,
                columns: false,
            });
        }
        while let Some(Enter {
            frag,
            origin,
            acc,
            clip,
            owner,
            stuck,
            block,
            columns,
        }) = stack.pop()
        {
            let abs = frag.rect().translate(origin.x, origin.y);
            match frag {
                Fragment::Text(t) => {
                    let Some(viewport) = viewport else { continue };
                    // (Transparent text counts: it is painted.)
                    if t.style.visibility != Visibility::Visible {
                        continue;
                    }
                    // Text that waits for its web font is not painted.
                    if t.runs.iter().any(|r| r.font.is_unseen())
                        && t.runs
                            .iter()
                            .all(|r| r.font.is_unseen() || r.glyphs.is_empty())
                    {
                        continue;
                    }
                    if let Some(node) = owner.or(t.node) {
                        let rect = mapped(&acc, abs);
                        let visible = rect.intersect(&clip).intersect(&viewport);
                        if area(&visible) > 0.0 && t.text.chars().any(|c| !c.is_whitespace()) {
                            out.items.push(PaintedItem {
                                node,
                                kind: if t.style.color.a > 0.0
                                    || !t.style.text_shadow.is_empty()
                                    || (t.style.text_stroke_width > 0.0
                                        && t.style.text_stroke_color.unwrap_or(t.style.color).a
                                            > 0.0)
                                {
                                    PaintedKind::Text
                                } else {
                                    PaintedKind::TransparentText
                                },
                                visible,
                                rect,
                            });
                        }
                    }
                }
                Fragment::Line(l) => {
                    for c in l.children.iter().rev() {
                        stack.push(Enter {
                            frag: c,
                            origin: abs.origin(),
                            acc,
                            clip,
                            owner,
                            stuck,
                            block,
                            columns,
                        });
                    }
                }
                Fragment::Box(b) => {
                    if b.style.opacity <= 0.0 {
                        continue;
                    }
                    let acc = accumulate_transform(acc, b, abs.origin());
                    let border_box = mapped(&acc, abs);
                    let element = b.node.filter(|_| b.pseudo.is_none());
                    let mut first = false;
                    if let (Some(open), Some(n)) = (&mut open, element) {
                        first = open.present.insert(n);
                        if first {
                            open.own[block].1.push(n);
                        }
                        // (No block to remember any more.)
                        if first
                            && !remembered(b, columns)
                            && let Some(before) = open.memo.blocks.remove(&n)
                        {
                            open.old.extend(before.own);
                        }
                    }
                    // Fixed and sticky boxes move with the viewport: their
                    // moves are not layout shifts (nor their contents').
                    let stuck =
                        stuck || matches!(b.style.position, Position::Fixed | Position::Sticky);
                    if !stuck
                        && let Some(n) = element
                        && seen_boxes.insert(n)
                    {
                        // Boxes that do not show have no visual representation.
                        let shown = b.style.visibility == Visibility::Visible;
                        out.boxes.push(ShiftBox {
                            node: n,
                            layout: abs,
                            visual: border_box,
                            visible: if shown {
                                border_box.intersect(&clip)
                            } else {
                                Rect::new(0.0, 0.0, 0.0, 0.0)
                            },
                        });
                    }
                    let shows = b.style.visibility == Visibility::Visible;
                    // Generated content belongs to its originating element.
                    if shows
                        && let Some(viewport) = viewport
                        && let Some(node) = b.node
                    {
                        let padding = abs.deflate(b.border);
                        let mut push = |kind: PaintedKind, rect: Rect| {
                            let visible = rect.intersect(&clip).intersect(&viewport);
                            if area(&visible) > 0.0 {
                                out.items.push(PaintedItem {
                                    node,
                                    kind,
                                    visible,
                                    rect,
                                });
                            }
                        };
                        if b.kind == BoxFragmentKind::Replaced {
                            push(
                                PaintedKind::Replaced,
                                mapped(&acc, padding.deflate(b.padding)),
                            );
                        }
                        let mut decorated = false;
                        for image in b.style.backgrounds.background.images.iter().flatten() {
                            match image.url() {
                                Some(url) => push(
                                    PaintedKind::BackgroundImage(url.clone()),
                                    mapped(&acc, padding),
                                ),
                                None => decorated = true,
                            }
                        }
                        let s = &b.style;
                        let border = |side: &rustomium_style::computed::BorderSide, w: f32| {
                            w > 0.0
                                && side.color.a > 0.0
                                && !matches!(side.style, BorderStyle::None | BorderStyle::Hidden)
                        };
                        decorated = decorated
                            || s.background_color.a > 0.0
                            || !s.backgrounds.box_shadow.is_empty()
                            || border(&s.border.top, b.border.top)
                            || border(&s.border.right, b.border.right)
                            || border(&s.border.bottom, b.border.bottom)
                            || border(&s.border.left, b.border.left);
                        if decorated {
                            push(PaintedKind::Decoration, border_box);
                        }
                    }
                    if b.children.is_empty() {
                        continue;
                    }
                    let clip = if b.clips_overflow() {
                        clip.intersect(&mapped(&acc, abs.deflate(b.border)))
                    } else {
                        clip
                    };
                    let owner = match b.kind {
                        BoxFragmentKind::Block | BoxFragmentKind::Replaced if element.is_some() => {
                            element
                        }
                        _ => owner,
                    };
                    let outer = columns;
                    let columns = columns || b.style.multicol.is_multicol();
                    let mut block = block;
                    if let Some(open) = &mut open
                        && let Some(n) = element
                        && first
                        && remembered(b, outer)
                    {
                        let same = |k: &ScannedBlock| {
                            FragmentList::ptr_eq(&k.children, &b.children)
                                && k.origin == abs.origin()
                                && k.acc == acc
                                && k.clip == clip
                                && k.stuck == stuck
                        };
                        if open.memo.blocks.get(&n).is_some_and(same) {
                            continue;
                        }
                        block = open.own.len();
                        open.own.push((Some(n), Vec::new()));
                        let now = ScannedBlock {
                            children: b.children.clone(),
                            origin: abs.origin(),
                            acc,
                            clip,
                            stuck,
                            own: Vec::new(),
                        };
                        if let Some(before) = open.memo.blocks.insert(n, now) {
                            open.old.extend(before.own);
                        }
                    }
                    for c in b.children.iter().rev() {
                        stack.push(Enter {
                            frag: c,
                            origin: abs.origin(),
                            acc,
                            clip,
                            owner,
                            stuck,
                            block,
                            columns,
                        });
                    }
                }
            }
        }
        if let Some(Open {
            memo,
            own,
            mut old,
            present,
        }) = open
        {
            for (block, own) in own {
                match block {
                    None => memo.top = own,
                    Some(n) => {
                        if let Some(b) = memo.blocks.get_mut(&n) {
                            b.own = own;
                        }
                    }
                }
            }
            // What was in the blocks scanned and is in none of them now
            // (or has become fixed), with the blocks in it.
            while let Some(n) = old.pop() {
                if seen_boxes.contains(&n) {
                    continue;
                }
                out.gone.push(n);
                if !present.contains(&n)
                    && let Some(b) = memo.blocks.remove(&n)
                {
                    old.extend(b.own);
                }
            }
        }
        out
    }
}
