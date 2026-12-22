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

use rustomium_dom::NodeId;
use rustomium_style::computed::{BorderStyle, Position, Visibility};

use crate::fragment::{BoxFragmentKind, Fragment, FragmentTree};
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
        let mut seen_boxes = std::collections::HashSet::new();
        let mut stack: Vec<Enter<'_>> = Vec::new();
        for c in self.root.children.iter().rev() {
            stack.push(Enter {
                frag: c,
                origin: Point::ZERO,
                acc: None,
                clip: EVERYTHING,
                owner: None,
                stuck: false,
            });
        }
        while let Some(Enter {
            frag,
            origin,
            acc,
            clip,
            owner,
            stuck,
        }) = stack.pop()
        {
            let abs = frag.rect().translate(origin.x, origin.y);
            match frag {
                Fragment::Text(t) => {
                    let Some(viewport) = viewport else { continue };
                    // (Transparent text counts: it is painted.)
                    let shows = t.style.visibility == Visibility::Visible
                        && t.text.chars().any(|c| !c.is_whitespace());
                    let node = owner.or(t.node);
                    if shows && let Some(node) = node {
                        let rect = mapped(&acc, abs);
                        let visible = rect.intersect(&clip).intersect(&viewport);
                        if area(&visible) > 0.0 {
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
                    for c in b.children.iter().rev() {
                        stack.push(Enter {
                            frag: c,
                            origin: abs.origin(),
                            acc,
                            clip,
                            owner,
                            stuck,
                        });
                    }
                }
            }
        }
        out
    }
}
