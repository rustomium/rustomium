//! The renderer's side of accessibility (`docs/design-accessibility.md`):
//! after the browser enabled it (an assistive technology asked for the
//! tree), rebuild the document's tree when the DOM, the layout or the
//! focus changed (at most every [`MIN_INTERVAL`], or four times the last
//! build's cost), send the nodes that changed, and perform actions.

use std::collections::HashMap;
use std::time::{Duration, Instant};

use rustomium_accessibility::protocol::{AxActionKind, AxRect, AxRequest};
use rustomium_accessibility::serialize::Serializer;
use rustomium_accessibility::tree::{DEFAULT_MAX_NODES, key_node};
use rustomium_accessibility::{AxDisplay, AxFrame, AxSource, AxStyle};
use rustomium_dom::{Dom, NodeId};
use rustomium_style::ComputedStyles;
use rustomium_style::computed::{
    ComputedValues, Content, ContentItem, Display, DisplayOutside, Overflow, StyleLookup,
    Visibility,
};

use super::Renderer;
use crate::engine::Engine;
use crate::protocol::{ClickModifiers, FromRenderer, MouseButton};

/// Shortest time between two updates.
const MIN_INTERVAL: Duration = Duration::from_millis(100);

/// What the last tree was built from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Stamp {
    generation: u64,
    dom: Option<u64>,
    layouts: u64,
    focus: Option<NodeId>,
    scroll: (u32, u32),
}

/// Accessibility state of a renderer.
#[derive(Debug, Default)]
pub(crate) struct AxState {
    enabled: bool,
    serializer: Serializer,
    built: Option<Stamp>,
    next_at: Option<Instant>,
    /// Something changed since the last build (an update is due at
    /// `next_at`).
    pending: bool,
}

impl AxState {
    /// When the loop must wake for the next update.
    pub(crate) fn deadline(&self) -> Option<Instant> {
        (self.enabled && self.pending).then(|| self.next_at.unwrap_or_else(Instant::now))
    }
}

/// The document as the tree builder sees it.
struct Source<'a> {
    dom: &'a Dom,
    styles: HashMap<NodeId, &'a ComputedStyles>,
    bounds: HashMap<NodeId, AxRect>,
    frames: HashMap<NodeId, AxFrame>,
    focused: Option<NodeId>,
    links: &'a dyn Fn(NodeId) -> Option<String>,
}

fn content_text(c: &Content) -> Option<String> {
    match c {
        Content::Items(items) => {
            let mut s = String::new();
            for i in items.iter() {
                match i {
                    ContentItem::String(t) | ContentItem::Attr(t) => s.push_str(t),
                    _ => {}
                }
            }
            (!s.is_empty()).then_some(s)
        }
        _ => None,
    }
}

fn ax_style(v: &ComputedValues) -> AxStyle {
    AxStyle {
        display: match v.display {
            Display::None => AxDisplay::None,
            Display::Contents => AxDisplay::Contents,
            Display::Normal {
                outside: DisplayOutside::Inline,
                ..
            } => AxDisplay::Inline,
            _ => AxDisplay::Block,
        },
        visible: v.visibility == Visibility::Visible,
        before: None,
        after: None,
        scrollable: !matches!(v.overflow_y, Overflow::Visible | Overflow::Clip),
    }
}

impl AxSource for Source<'_> {
    fn dom(&self) -> &Dom {
        self.dom
    }

    fn style(&self, el: NodeId) -> Option<AxStyle> {
        let doc = self.dom.node_document(el);
        let styles = self.styles.get(&doc)?;
        let es = styles.element_styles(el)?;
        let mut s = ax_style(&es.primary);
        s.before = es.before.as_ref().and_then(|b| content_text(&b.content));
        s.after = es.after.as_ref().and_then(|a| content_text(&a.content));
        Some(s)
    }

    fn bounds(&self, node: NodeId) -> Option<AxRect> {
        self.bounds.get(&node).copied()
    }

    fn focused(&self) -> Option<NodeId> {
        self.focused
    }

    fn frame(&self, el: NodeId) -> Option<AxFrame> {
        self.frames.get(&el).copied()
    }

    fn link_url(&self, el: NodeId) -> Option<String> {
        (self.links)(el)
    }
}

/// Styles, bounds and in-process frames of `engine` and its frames.
fn collect<'a>(
    engine: &'a Engine,
    document: NodeId,
    styles: &mut HashMap<NodeId, &'a ComputedStyles>,
    bounds: &mut HashMap<NodeId, AxRect>,
    frames: &mut HashMap<NodeId, AxFrame>,
    depth: u32,
) {
    if let Some(s) = engine.styles() {
        styles.insert(document, s);
    }
    if let Some(tree) = engine.last_layout() {
        rustomium_accessibility::bounds::collect(tree, bounds);
        let size = tree.document_size();
        bounds.insert(
            document,
            AxRect {
                x: 0.0,
                y: 0.0,
                width: size.width,
                height: size.height,
            },
        );
    }
    if depth > 8 {
        return;
    }
    for (&element, child) in &engine.children {
        let (sx, sy) = child.engine.scroll;
        frames.insert(
            element,
            AxFrame::Local {
                document: child.document,
                offset: (child.content.x - sx, child.content.y - sy),
            },
        );
        collect(
            &child.engine,
            child.document,
            styles,
            bounds,
            frames,
            depth + 1,
        );
    }
}

impl Renderer {
    /// A message of [`crate::protocol::ToRenderer::Accessibility`].
    pub(super) fn accessibility_request(&mut self, req: AxRequest) {
        match req {
            AxRequest::Enable(on) => {
                self.ax.enabled = on;
                self.ax.serializer.reset();
                self.ax.built = None;
                self.ax.pending = on;
                self.ax.next_at = None;
            }
            AxRequest::Action { node, action } => {
                if self.ax.enabled {
                    self.accessibility_action(key_node(node), action);
                    self.ax.pending = true;
                }
            }
        }
    }

    fn stamp(&mut self) -> Option<Stamp> {
        let focus = self.doc.as_mut()?.with_page(|p| p.focused()).flatten();
        let doc = self.doc.as_ref()?;
        let engine = doc.engine.borrow();
        Some(Stamp {
            generation: doc.generation,
            dom: doc.dom_version(),
            layouts: engine.layout_count,
            focus,
            scroll: (engine.scroll.0 as u32, engine.scroll.1 as u32),
        })
    }

    /// Rebuilds and sends the tree when something changed (called after
    /// every turn of the loop; nothing happens until enabled).
    pub(super) fn accessibility_update(&mut self) {
        if !self.ax.enabled {
            return;
        }
        let Some(stamp) = self.stamp() else { return };
        if self.ax.built == Some(stamp) {
            self.ax.pending = false;
            return;
        }
        // Wait for the layout of the change (the next frame), unless the
        // page is hidden (it does not render).
        if self.doc.as_ref().is_some_and(|d| d.dirty) && !self.hidden {
            self.ax.pending = true;
            return;
        }
        let now = Instant::now();
        if let Some(t) = self.ax.next_at
            && now < t
        {
            self.ax.pending = true;
            return;
        }
        if self
            .ax
            .built
            .is_some_and(|b| b.generation != stamp.generation)
        {
            // A new document: everything is new.
            self.ax.serializer.reset();
        }
        let started = Instant::now();
        let Some(update) = self.build_accessibility(stamp.focus) else {
            return;
        };
        let cost = started.elapsed();
        if std::env::var_os("RUSTOMIUM_TRACE_A11Y").is_some() {
            eprintln!(
                "rustomium-renderer: accessibility update: {} nodes ({} total), {} announcements, built in {:.2} ms",
                update.as_ref().map_or(0, |u| u.nodes.len()),
                self.ax.serializer.len(),
                update.as_ref().map_or(0, |u| u.announcements.len()),
                cost.as_secs_f64() * 1000.0
            );
        }
        self.ax.built = Some(stamp);
        self.ax.pending = false;
        self.ax.next_at = Some(Instant::now() + MIN_INTERVAL.max(cost * 4));
        if let Some(u) = update {
            self.send(FromRenderer::AxUpdate(Box::new(u)));
        }
    }

    fn build_accessibility(
        &mut self,
        focused: Option<NodeId>,
    ) -> Option<Option<rustomium_accessibility::AxTreeUpdate>> {
        let remote: Vec<(NodeId, u64)> = self
            .doc
            .as_mut()?
            .with_page(|p| rustomium_bindings::oopif::remote_frames(p.env()))
            .unwrap_or_default();
        let doc = self.doc.as_ref()?;
        let (dom, document) = doc.dom()?;
        // Content boxes of out-of-process frames (their trees are grafted
        // there by the browser).
        let remote: Vec<(NodeId, u64, (f32, f32))> = {
            let mut engine = doc.engine.borrow_mut();
            remote
                .into_iter()
                .map(|(el, w)| {
                    let o = engine
                        .frame_content_box(&dom, document, el)
                        .map_or((0.0, 0.0), |r| (r.x, r.y));
                    (el, w, o)
                })
                .collect()
        };
        let engine = doc.engine.borrow();
        let mut styles = HashMap::new();
        let mut bounds = HashMap::new();
        let mut frames = HashMap::new();
        collect(&engine, document, &mut styles, &mut bounds, &mut frames, 0);
        for (el, window, offset) in remote {
            frames.insert(el, AxFrame::Remote { window, offset });
        }
        let links = |n: NodeId| doc.link_for(n).map(|(url, _)| url);
        let src = Source {
            dom: &dom,
            styles,
            bounds,
            frames,
            focused,
            links: &links,
        };
        let built = rustomium_accessibility::tree::build(&src, document, DEFAULT_MAX_NODES);
        if built.truncated {
            eprintln!("rustomium-renderer: accessibility tree cut at {DEFAULT_MAX_NODES} nodes");
        }
        Some(self.ax.serializer.update(built))
    }

    /// The centre of a node's box (document coordinates of the top-level
    /// document; nodes of in-process frames are offset).
    fn ax_center(&self, node: NodeId) -> Option<(f32, f32)> {
        let doc = self.doc.as_ref()?;
        let (dom, document) = doc.dom()?;
        let mut engine = doc.engine.borrow_mut();
        if !dom.contains(node) {
            return None;
        }
        let d = dom.node_document(node);
        let (e, (ox, oy)) = if d == document {
            (&mut *engine, (0.0, 0.0))
        } else {
            engine.engine_for(d)?
        };
        let tree = e.last_layout()?;
        let r = tree.bounding_box(node)?;
        Some((r.x + r.width / 2.0 + ox, r.y + r.height / 2.0 + oy))
    }

    fn accessibility_action(&mut self, node: NodeId, action: AxActionKind) {
        let exists = self
            .doc
            .as_ref()
            .and_then(|d| d.dom())
            .is_some_and(|(dom, _)| dom.contains(node) && dom.element(node).is_some());
        if !exists {
            return;
        }
        match action {
            AxActionKind::Focus => {
                if let Some(doc) = self.doc.as_mut() {
                    doc.with_page(|p| p.focus_at(Some(node)));
                    doc.after_script();
                }
            }
            AxActionKind::Click => {
                // As a click at the element's centre (default actions,
                // user activation), when that is where it is hit.
                let hit = self.ax_center(node).filter(|&(x, y)| {
                    let target = self.element_at(x, y);
                    let dom = self.doc.as_ref().and_then(|d| d.dom());
                    target.zip(dom).is_some_and(|(t, (dom, _))| {
                        t == node || dom.is_inclusive_ancestor(node, t)
                    })
                });
                match hit {
                    Some((x, y)) => {
                        self.click(x, y, MouseButton::Primary, ClickModifiers::default())
                    }
                    None => {
                        if let Some(doc) = self.doc.as_mut() {
                            doc.with_page(|p| p.focus_at(Some(node)));
                            doc.with_page(|p| p.dispatch_simple_event(node, "click", true));
                            doc.after_script();
                        }
                    }
                }
            }
            AxActionKind::ScrollIntoView => {
                if let Some((_, y)) = self.ax_center(node) {
                    let h = self.viewport.height;
                    let y = (y - h / 2.0).max(0.0);
                    if let Some(doc) = self.doc.as_ref() {
                        doc.engine.borrow_mut().scroll = (0.0, y);
                    }
                    self.send(FromRenderer::ScrollTo { x: 0.0, y });
                }
            }
            AxActionKind::SetValue(v) => self.ax_set_value(node, &v),
            AxActionKind::SetNumericValue(n) => {
                self.ax_set_value(node, &rustomium_forms::number::serialize_float(n));
            }
            AxActionKind::Increment | AxActionKind::Decrement => {
                let up = action == AxActionKind::Increment;
                let next = self
                    .doc
                    .as_ref()
                    .and_then(|d| d.dom())
                    .and_then(|(dom, _)| {
                        let v = rustomium_forms::value::value_as_number(&dom, node)?;
                        let step = rustomium_forms::value::typed_attribute(&dom, node, "step")
                            .filter(|s| *s > 0.0)
                            .unwrap_or(1.0);
                        let mut n = if up { v + step } else { v - step };
                        if let Some(max) =
                            rustomium_forms::value::typed_attribute(&dom, node, "max")
                        {
                            n = n.min(max);
                        }
                        if let Some(min) =
                            rustomium_forms::value::typed_attribute(&dom, node, "min")
                        {
                            n = n.max(min);
                        }
                        Some(rustomium_forms::number::serialize_float(n))
                    });
                if let Some(v) = next {
                    self.ax_set_value(node, &v);
                }
            }
            AxActionKind::Expand | AxActionKind::Collapse => {
                let open = action == AxActionKind::Expand;
                if let Some(doc) = self.doc.as_mut() {
                    doc.with_dom_mut(|dom, _| {
                        let is_details = dom.is_html_element(node, "details");
                        let details = if is_details {
                            Some(node)
                        } else {
                            dom.parent_element(node)
                                .filter(|&p| dom.is_html_element(p, "details"))
                        };
                        if let Some(d) = details {
                            if open {
                                dom.set_attribute(d, "open", "");
                            } else {
                                dom.remove_attribute(d, "open");
                            }
                        }
                    });
                    doc.after_script();
                }
            }
            AxActionKind::SetSelection { anchor, focus } => {
                if let Some(doc) = self.doc.as_mut() {
                    doc.with_dom_mut(|dom, _| {
                        let v = rustomium_forms::value::value(dom, node);
                        let a = rustomium_forms::value::byte_offset(&v, anchor as usize);
                        let f = rustomium_forms::value::byte_offset(&v, focus as usize);
                        let sel = rustomium_dom::forms::TextSelection {
                            start: a.min(f),
                            end: a.max(f),
                            direction: rustomium_dom::forms::SelectionDirection::None,
                        };
                        rustomium_forms::value::set_selection(dom, node, sel);
                    });
                }
            }
        }
    }

    /// Sets a control's value as the user would: `input`, then `change`.
    fn ax_set_value(&mut self, node: NodeId, value: &str) {
        let Some(doc) = self.doc.as_mut() else { return };
        let changed = doc
            .with_dom_mut(|dom, _| {
                let editable = rustomium_forms::types::is_text_control(dom, node)
                    || dom.is_html_element(node, "input");
                editable
                    && rustomium_forms::owner::is_mutable(dom, node)
                    && rustomium_forms::value::set_value(dom, node, value)
            })
            .unwrap_or(false);
        if changed {
            doc.with_page(|p| {
                p.dispatch_simple_event(node, "input", true);
                p.dispatch_simple_event(node, "change", true);
            });
            doc.after_script();
        }
    }
}
