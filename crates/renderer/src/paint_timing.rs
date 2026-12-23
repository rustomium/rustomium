//! What a frame painted, for the performance timeline (the embedder side
//! of `rustomium_bindings::timeline`): [`Engine::painted`] walks the
//! frame's fragment tree ([`rustomium_layout::FragmentTree::paint_scan`])
//! and decides which content is contentful: text, `<img>` elements and
//! CSS background images whose image has been decoded, `<canvas>`
//! elements with a context, inline `<svg>`. Images that have not loaded
//! paint nothing; backgrounds, borders, gradients and form controls paint
//! but are not contentful.

use std::hash::{Hash, Hasher};

use rustomium_bindings::view::{
    PaintedBox, PaintedContent, PaintedContentKind, PaintedFrame, RectF,
};
use rustomium_dom::{Dom, NodeId};
use rustomium_layout::{PaintedKind, Rect};

use crate::engine::Engine;

fn rect_f(r: Rect) -> RectF {
    RectF {
        x: f64::from(r.x),
        y: f64::from(r.y),
        width: f64::from(r.width),
        height: f64::from(r.height),
    }
}

impl Engine {
    /// See [`rustomium_bindings::view::ViewHost::painted`]: `document` is
    /// this engine's document or that of a frame below it. With `fresh`,
    /// a stale layout is redone first (hosts that do not paint); without,
    /// the frame is the last layout, the one the last paint showed (a
    /// renderer: DOM changes since then are the next frame's, and laying
    /// them out here would only add a layout between paint and the tasks
    /// that follow it).
    pub(crate) fn painted(
        &mut self,
        dom: &Dom,
        document: NodeId,
        key: u64,
        content: bool,
        fresh: bool,
    ) -> Option<PaintedFrame> {
        if !fresh {
            let frame = self.frame_docs.iter().any(|&(_, d)| d == document);
            let laid_out = if frame {
                // (A frame that has no engine yet has painted nothing.)
                self.engine_for(document)?.0.last_layout().is_some()
            } else {
                self.last_layout().is_some()
            };
            if laid_out {
                let engine = if frame {
                    self.engine_for(document)?.0
                } else {
                    self
                };
                return engine.painted_here(dom, document, key, content, false);
            }
        }
        // A frame document is laid out by its frame's engine (never by
        // this one: that would replace the page's layout and styles, and
        // with them the before-change styles of its transitions).
        self.engine_for_document(dom, document)
            .painted_here(dom, document, key, content, true)
    }

    /// [`Engine::painted`] for this engine's own document.
    fn painted_here(
        &mut self,
        dom: &Dom,
        document: NodeId,
        key: u64,
        content: bool,
        fresh: bool,
    ) -> Option<PaintedFrame> {
        let mut h = std::collections::hash_map::DefaultHasher::new();
        if fresh {
            self.ensure_layout(dom, document);
            dom.version().hash(&mut h);
        } else {
            // (Paint-only changes patch the layout in place.)
            self.hash_layout_inputs(&mut h);
        }
        self.layout_count.hash(&mut h);
        content.hash(&mut h);
        let mut shown = 0;
        if content {
            // (The boxes only depend on the layout.)
            let mut h_shown = std::collections::hash_map::DefaultHasher::new();
            let h = &mut h_shown;
            self.scroll.0.to_bits().hash(h);
            self.scroll.1.to_bits().hash(h);
            self.viewport.width.to_bits().hash(h);
            self.viewport.height.to_bits().hash(h);
            self.images.len().hash(h);
            self.broken_images.len().hash(h);
            self.css_images.len().hash(h);
            self.canvas_images.borrow().len().hash(h);
            self.webgl_surfaces.borrow().len().hash(h);
            shown = h_shown.finish();
        }
        shown.hash(&mut h);
        // Never 0 (the key of "no frame yet").
        let new_key = h.finish() | 1;
        let viewport = Rect::new(
            self.scroll.0,
            self.scroll.1,
            self.viewport.width,
            self.viewport.height,
        );
        if new_key == key {
            return Some(PaintedFrame {
                key,
                unchanged: true,
                viewport: rect_f(viewport),
                ..Default::default()
            });
        }
        // A layout older than the DOM (the frame painted before the last
        // changes) has boxes of nodes removed since: they are not in the
        // frame's document any more.
        let stale = !fresh && !self.layout_dom_current(dom, document);
        let (last, last_shown, mut memo) = std::mem::take(&mut self.scanned);
        // Only what changed since the frame asked about, if that is the
        // last one looked at (for its content: also with the same images
        // and at the same place).
        let partial = key != 0 && key == last && (!content || last_shown == Some(shown));
        if !partial {
            memo.clear();
        }
        let viewport_shown = content.then_some(viewport);
        let scan = self
            .last_layout()?
            .paint_scan_changes(viewport_shown, &mut memo);
        // (Without the boxes of nodes removed since, the frame is no base
        // for the next.)
        self.scanned = if stale {
            Default::default()
        } else {
            (new_key, content.then_some(shown), memo)
        };
        let connected =
            |n: NodeId| !stale || (dom.contains(n) && dom.shadow_including_root(n) == document);
        let mut content = Vec::with_capacity(scan.items.len());
        for item in scan.items {
            if !connected(item.node) {
                continue;
            }
            let mut natural = None;
            let mut url = None;
            let kind = match &item.kind {
                PaintedKind::Text => PaintedContentKind::Text,
                PaintedKind::TransparentText => PaintedContentKind::Contentful,
                PaintedKind::Decoration => PaintedContentKind::Decoration,
                PaintedKind::BackgroundImage(u) => match self.css_images.get(u) {
                    Some(img) => {
                        natural = Some((f64::from(img.width()), f64::from(img.height())));
                        url = Some(u.to_string());
                        PaintedContentKind::Image
                    }
                    // Not loaded: nothing painted.
                    None => continue,
                },
                PaintedKind::Replaced => {
                    let name = dom
                        .element(item.node)
                        .map(|e| e.local_name.to_string())
                        .unwrap_or_default();
                    match name.as_str() {
                        "img" | "image" | "input" if self.images.contains_key(&item.node) => {
                            if self.broken_images.contains(&item.node) {
                                continue;
                            }
                            let (_, size) = &self.images[&item.node];
                            natural = Some((f64::from(size.width), f64::from(size.height)));
                            PaintedContentKind::Image
                        }
                        "img" | "image" if self.ratio_only.contains_key(&item.node) => {
                            PaintedContentKind::Image
                        }
                        // An image that has not loaded paints nothing.
                        "img" | "image" => continue,
                        "canvas" => {
                            if self.canvas_images.borrow().contains_key(&item.node)
                                || self.webgl_surfaces.borrow().contains_key(&item.node)
                            {
                                PaintedContentKind::Contentful
                            } else {
                                // (The script side knows canvases with a
                                // context that have not been painted yet.)
                                PaintedContentKind::Decoration
                            }
                        }
                        "svg" if self.svg_contentful(dom, item.node) => {
                            PaintedContentKind::Contentful
                        }
                        "svg" => PaintedContentKind::Decoration,
                        // Frames paint their own documents.
                        "iframe" | "frame" | "embed" | "object" => continue,
                        _ => PaintedContentKind::Decoration,
                    }
                }
            };
            content.push(PaintedContent {
                node: item.node,
                kind,
                visible: rect_f(item.visible),
                rect: rect_f(item.rect),
                natural,
                url,
            });
        }
        Some(PaintedFrame {
            key: new_key,
            unchanged: false,
            partial,
            gone: scan.gone,
            viewport: rect_f(viewport),
            content,
            boxes: scan
                .boxes
                .into_iter()
                .filter(|b| connected(b.node))
                .map(|b| PaintedBox {
                    node: b.node,
                    layout: rect_f(b.layout),
                    visual: rect_f(b.visual),
                    visible: rect_f(b.visible),
                })
                .collect(),
        })
    }
}

impl Engine {
    /// Whether an `<svg>` root renders graphics: a shape, text, an image
    /// or a `<use>` outside the non-rendered containers (`<defs>`,
    /// `<symbol>`, paint servers), with a box.
    fn svg_contentful(&self, dom: &Dom, svg: NodeId) -> bool {
        use rustomium_style::computed::{Display, StyleLookup};
        const SKIP: &[&str] = &[
            "defs",
            "title",
            "desc",
            "style",
            "script",
            "metadata",
            "symbol",
            "clipPath",
            "mask",
            "linearGradient",
            "radialGradient",
            "pattern",
            "marker",
            "filter",
        ];
        const GRAPHICS: &[&str] = &[
            "rect",
            "circle",
            "ellipse",
            "line",
            "polyline",
            "polygon",
            "path",
            "text",
            "image",
            "use",
            "foreignObject",
        ];
        let Some(styles) = self.styles() else {
            return true;
        };
        let mut stack: Vec<NodeId> = dom.children(svg).collect();
        while let Some(n) = stack.pop() {
            let Some(e) = dom.element(n) else { continue };
            if SKIP.contains(&&*e.local_name) {
                continue;
            }
            let shown = styles
                .element_styles(n)
                .is_some_and(|s| !matches!(s.primary.display, Display::None));
            if !shown {
                continue;
            }
            if GRAPHICS.contains(&&*e.local_name) {
                return true;
            }
            stack.extend(dom.children(n));
        }
        false
    }
}
