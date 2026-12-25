//! The renderer's style and layout queries for embedders that drive their
//! own [`rustomium_script::Page`] (the WPT testharness runner in xtask).
//!
//! [`LayoutHost`] owns an [`Engine`] (the same style → layout state the
//! renderer's documents use, see [`crate::engine`]) and answers the layout
//! queries of [`ViewHost`] from it: computed styles, element geometry, hit
//! testing, the document size, scrolling, caret positions and range
//! rectangles. The embedder feeds it what the renderer's document loader
//! would: `<link rel=stylesheet>` sheets (and the `@import`s of sheets),
//! decoded `<img>` images, and font changes. Inline `<style>` sheets are
//! read from the DOM by the stylist itself.
//!
//! Nested browsing contexts are not laid out (their nodes answer as not
//! rendered).

use std::cell::RefCell;
use std::rc::Rc;
use std::sync::Arc;

use rustomium_dom::{Dom, NodeId};
use rustomium_gfx::Image;
use rustomium_layout::Size;
use rustomium_script::{ElementMetrics, RectF, ScrollSnap, ScrollStyle, ViewHost, ViewportInfo};
use rustomium_style::stylesheet::Stylesheet;
use rustomium_text::FontContext;

use crate::engine::Engine;
use crate::protocol::Viewport;

/// Style and layout of one document, answering [`ViewHost`] layout queries
/// (see the module docs).
#[derive(Debug)]
pub struct LayoutHost {
    engine: RefCell<Engine>,
}

impl LayoutHost {
    /// A host laying out with `fonts` in a `width` × `height` viewport
    /// (CSS px, device pixel ratio 1, light colour scheme).
    pub fn new(fonts: Rc<RefCell<FontContext>>, width: f32, height: f32) -> LayoutHost {
        let viewport = Viewport {
            width,
            height,
            scale: 1.0,
            dark: false,
        };
        LayoutHost {
            engine: RefCell::new(Engine::new(fonts, viewport)),
        }
    }

    /// Sets (or replaces) the sheet of a `<link rel=stylesheet>` element
    /// (with its `@import`s attached).
    pub fn set_external_stylesheet(&self, owner: NodeId, sheet: Arc<Stylesheet>) {
        let mut e = self.engine.borrow_mut();
        e.stylist.set_external_stylesheet_parsed(owner, sheet);
        e.invalidate_style();
    }

    /// Removes the sheet of a `<link>` element.
    pub fn remove_external_stylesheet(&self, owner: NodeId) {
        let mut e = self.engine.borrow_mut();
        e.stylist.remove_external_stylesheet(owner);
        e.invalidate_style();
    }

    /// Replaces the parsed sheet of the `<style>` elements whose text is
    /// `text` (after attaching its `@import`s, or to give it a base URL).
    pub fn set_style_element_sheet(&self, text: &str, sheet: Arc<Stylesheet>) {
        let mut e = self.engine.borrow_mut();
        e.stylist.set_style_element_sheet(text, sheet);
        e.invalidate_style();
    }

    /// The decoded image of an `<img>` element: its natural size in CSS px,
    /// and the natural aspect ratio of an image without a natural size.
    pub fn set_image(
        &self,
        node: NodeId,
        image: Image,
        width: f32,
        height: f32,
        ratio: Option<f32>,
    ) {
        let mut e = self.engine.borrow_mut();
        e.images.insert(node, (image, Size::new(width, height)));
        e.broken_images.remove(&node);
        match ratio {
            Some(r) => e.ratio_only.insert(node, r),
            None => e.ratio_only.remove(&node),
        };
        e.invalidate_replaced_sizes();
    }

    /// The CSS image URLs (`background-image: url()` and the like) the
    /// layouts since the last call used, taken (computed URLs: relative
    /// ones are resolved against the document base URL).
    /// Each comes with the frame document that uses it, if that is not the
    /// page's own.
    pub fn take_wanted_css_images(&self) -> Vec<(Option<NodeId>, std::sync::Arc<str>)> {
        self.engine.borrow_mut().take_wanted_css_images()
    }

    /// A decoded CSS image (see [`LayoutHost::take_wanted_css_images`]).
    pub fn set_css_image(&self, url: std::sync::Arc<str>, image: Image) {
        self.engine.borrow_mut().insert_css_image(url, image);
    }

    /// The image of an `<img>` element failed to load, or it has none.
    pub fn set_broken_image(&self, node: NodeId) {
        let mut e = self.engine.borrow_mut();
        e.images.remove(&node);
        e.ratio_only.remove(&node);
        e.broken_images.insert(node);
        e.invalidate_replaced_sizes();
    }

    /// Fonts were registered: text is measured again at the next layout.
    pub fn fonts_changed(&self) {
        self.engine.borrow_mut().invalidate_fonts();
    }

    /// The nested browsing contexts of the page: (frame element, its
    /// document). Their documents are styled and laid out by engines of
    /// their own, in the frame element's content box.
    pub fn set_frames(&self, frames: Vec<(NodeId, NodeId)>) {
        let mut engine = self.engine.borrow_mut();
        if engine.frame_docs != frames {
            engine.frame_docs = frames;
            engine.invalidate_layout();
        }
    }

    /// Sets the element under the pointer (`:hover`) and the one being
    /// activated (`:active`), as the renderer's input handling does.
    pub fn set_pointer_state(&self, hover: Option<NodeId>, active: Option<NodeId>) {
        self.engine
            .borrow_mut()
            .set_element_state(crate::element_state::ElementState { hover, active });
    }

    /// Sets the focused element and whether it shows a focus indicator
    /// (`:focus`, `:focus-within`, `:focus-visible`).
    pub fn set_focus(&self, focused: Option<NodeId>, visible: bool) {
        let mut e = self.engine.borrow_mut();
        let visible = visible && focused.is_some();
        if e.forms.focused != focused || e.forms.focus_visible != visible {
            e.forms.focused = focused;
            e.forms.focus_visible = visible;
            e.invalidate_style();
        }
    }

    /// When the timeline needs its next frame (ms on the page clock), if
    /// anything is animating or waiting to start.
    pub fn animation_deadline(&self) -> Option<f64> {
        self.engine.borrow().animation_deadline()
    }

    /// Advances the document timeline (CSS animations and transitions,
    /// `element.animate()`) to `now` (ms on the page clock) and returns
    /// the animation events to dispatch, as `(target, pseudo-element
    /// ("::before", "::after", "::marker" or ""), event type, animation or
    /// property name, elapsed seconds)`.
    pub fn tick_animations(
        &self,
        dom: &Dom,
        document: NodeId,
        now: f64,
    ) -> Vec<(NodeId, &'static str, &'static str, String, f64)> {
        use rustomium_style::selectors::PseudoElement;
        let mut engine = self.engine.borrow_mut();
        // (A frame lays out: animations on progress timelines start.)
        engine.ensure_layout(dom, document);
        engine.tick_animations(dom, document, now);
        // Queries re-sample running effects at the new time (the tick
        // patches only the styles of the last layout).
        if !engine.timeline.borrow().is_empty() {
            engine.invalidate_style();
        }
        engine
            .take_animation_events(dom)
            .into_iter()
            .map(|e| {
                let pseudo = match e.target.1 {
                    Some(PseudoElement::Before) => "::before",
                    Some(PseudoElement::After) => "::after",
                    Some(PseudoElement::Marker) => "::marker",
                    _ => "",
                };
                (e.target.0, pseudo, e.kind.event_type(), e.name, e.elapsed)
            })
            .collect()
    }
}

fn rect(r: rustomium_layout::Rect) -> RectF {
    RectF {
        x: f64::from(r.x),
        y: f64::from(r.y),
        width: f64::from(r.width),
        height: f64::from(r.height),
    }
}

/// The layout queries only; everything else keeps the trait's defaults
/// (the embedder forwards these methods from its own host).
impl ViewHost for LayoutHost {
    fn viewport(&self) -> ViewportInfo {
        let v = self.engine.borrow().viewport;
        ViewportInfo {
            width: f64::from(v.width),
            height: f64::from(v.height),
            device_pixel_ratio: f64::from(v.scale),
            dark: v.dark,
        }
    }

    fn font_faces(
        &self,
        dom: &Dom,
        document: NodeId,
    ) -> Vec<rustomium_style::stylesheet::FontFaceRule> {
        self.engine.borrow_mut().font_faces(dom, document)
    }

    fn scroll_offset(&self) -> (f64, f64) {
        let (x, y) = self.engine.borrow().scroll;
        (f64::from(x), f64::from(y))
    }

    fn pointer_state(&self) -> (Option<NodeId>, Option<NodeId>) {
        let s = self.engine.borrow().element_state;
        (s.hover, s.active)
    }

    fn scroll_to(&self, dom: &Dom, document: NodeId, x: f64, y: f64, snap: ScrollSnap) {
        let mut engine = self.engine.borrow_mut();
        let pos = engine.document_scroll_target(dom, document, x as f32, y as f32, snap);
        engine.scroll = pos;
    }

    fn scroll_element(
        &self,
        dom: &Dom,
        document: NodeId,
        node: NodeId,
        x: f64,
        y: f64,
        snap: ScrollSnap,
    ) {
        self.engine.borrow_mut().scroll_element_to(
            dom,
            document,
            node,
            x as f32,
            y as f32,
            crate::snap::intent(snap),
        );
    }

    fn snap_position(
        &self,
        dom: &Dom,
        document: NodeId,
        node: Option<NodeId>,
        x: f64,
        y: f64,
        snap: ScrollSnap,
    ) -> (f64, f64) {
        crate::snap::snap_position(&self.engine, dom, document, node, x, y, snap)
    }

    fn scroll_style(&self, dom: &Dom, document: NodeId, node: NodeId) -> Option<ScrollStyle> {
        self.engine.borrow_mut().scroll_style(dom, document, node)
    }

    fn document_size(&self, dom: &Dom, document: NodeId) -> (f64, f64) {
        let s = self.engine.borrow_mut().document_size(dom, document);
        (f64::from(s.width), f64::from(s.height))
    }

    fn element_metrics(&self, dom: &Dom, document: NodeId, node: NodeId) -> Option<ElementMetrics> {
        self.engine.borrow_mut().metrics(dom, document, node)
    }

    fn element_geometry(
        &self,
        dom: &Dom,
        document: NodeId,
        node: NodeId,
        query: rustomium_script::GeometryQuery,
    ) -> Option<rustomium_script::Geometry> {
        self.engine
            .borrow_mut()
            .geometry(dom, document, node, query)
    }

    fn svg_geometry(
        &self,
        dom: &Dom,
        document: NodeId,
        node: NodeId,
    ) -> Option<rustomium_script::SvgGeometry> {
        self.engine.borrow_mut().svg_geometry(dom, document, node)
    }

    fn frames_changed(&self, frames: Vec<(NodeId, NodeId)>) {
        self.set_frames(frames);
    }

    fn intersections(
        &self,
        dom: &Dom,
        document: NodeId,
        query: &rustomium_bindings::view::IntersectionQuery,
    ) -> Vec<rustomium_bindings::view::IntersectionGeometry> {
        self.engine.borrow_mut().intersections(dom, document, query)
    }

    fn begin_observation(&self, dom: &Dom, document: NodeId, nodes: &[NodeId]) {
        self.engine
            .borrow_mut()
            .begin_observation(dom, document, nodes);
    }

    fn end_observation(&self) {
        self.engine.borrow_mut().end_observation();
    }

    fn box_sizes(
        &self,
        dom: &Dom,
        document: NodeId,
        nodes: &[NodeId],
    ) -> Vec<Option<rustomium_bindings::view::BoxSizes>> {
        self.engine.borrow_mut().box_sizes(dom, document, nodes)
    }

    fn painted(
        &self,
        dom: &Dom,
        document: NodeId,
        key: u64,
        content: bool,
    ) -> Option<rustomium_bindings::view::PaintedFrame> {
        self.engine
            .borrow_mut()
            .painted(dom, document, key, content, true)
    }

    fn hit_test(&self, dom: &Dom, document: NodeId, x: f64, y: f64) -> Option<NodeId> {
        self.engine
            .borrow_mut()
            .hit_test(dom, document, x as f32, y as f32)
    }

    fn computed_style(
        &self,
        dom: &Dom,
        document: NodeId,
        node: NodeId,
        pseudo: Option<&str>,
    ) -> Vec<(String, String)> {
        self.engine
            .borrow_mut()
            .computed_style(dom, document, node, pseudo)
    }

    fn computed_values(&self, dom: &Dom, document: NodeId, node: NodeId) -> Vec<(String, String)> {
        self.engine
            .borrow_mut()
            .computed_values(dom, document, node)
    }

    fn computed_style_without_layout(
        &self,
        dom: &Dom,
        document: NodeId,
        node: NodeId,
        pseudo: Option<&str>,
    ) -> Vec<(String, String)> {
        self.engine
            .borrow_mut()
            .computed_style_with(dom, document, node, pseudo, false, true)
    }

    fn computed_style_property(
        &self,
        dom: &Dom,
        document: NodeId,
        node: NodeId,
        pseudo: Option<&str>,
        name: &str,
        layout: bool,
    ) -> Option<String> {
        self.engine
            .borrow_mut()
            .computed_style_property(dom, document, node, pseudo, name, layout)
    }

    fn caret_position(&self, dom: &Dom, document: NodeId, x: f64, y: f64) -> Option<(NodeId, u32)> {
        let p = self
            .engine
            .borrow_mut()
            .caret_position(dom, document, x as f32, y as f32)?;
        Some((p.node, p.offset))
    }

    fn range_rects(
        &self,
        dom: &Dom,
        document: NodeId,
        range: &rustomium_dom::RangeBounds,
    ) -> Vec<RectF> {
        self.engine
            .borrow_mut()
            .range_rects(dom, document, range)
            .into_iter()
            .map(rect)
            .collect()
    }

    fn inner_text(&self, dom: &Dom, document: NodeId, node: NodeId) -> Option<String> {
        self.engine.borrow_mut().inner_text(dom, document, node)
    }

    fn timeline_progress(
        &self,
        dom: &Dom,
        document: NodeId,
        timeline: rustomium_style::timeline::TimelineSource,
    ) -> Option<rustomium_style::scroll_timeline::Progress> {
        self.engine
            .borrow_mut()
            .timeline_progress(dom, document, timeline)
    }

    fn nearest_scroller(&self, dom: &Dom, document: NodeId, node: NodeId) -> Option<NodeId> {
        self.engine
            .borrow_mut()
            .nearest_scroller(dom, document, node)
    }

    fn selection_text(&self, dom: &Dom, document: NodeId) -> Option<String> {
        self.engine.borrow_mut().selection_text(dom, document)
    }

    fn css_animations(
        &self,
        dom: &Dom,
        document: NodeId,
    ) -> Vec<rustomium_bindings::animations::CssAnimationInfo> {
        self.engine.borrow_mut().css_animations(dom, document)
    }

    fn css_animation_times(
        &self,
        dom: &Dom,
        document: NodeId,
        uid: u64,
    ) -> Option<(Option<f64>, Option<f64>, bool)> {
        self.engine
            .borrow_mut()
            .css_animation_times(dom, document, uid)
    }

    fn css_keyframes(
        &self,
        dom: &Dom,
        document: NodeId,
        uid: u64,
    ) -> Vec<rustomium_bindings::animations::CssKeyframeInfo> {
        self.engine.borrow_mut().css_keyframes(dom, document, uid)
    }

    fn control_css_animation(
        &self,
        dom: &Dom,
        document: NodeId,
        uid: u64,
        control: rustomium_style::timeline::Control,
        silent: bool,
    ) {
        self.engine
            .borrow_mut()
            .control_css_animation(dom, document, uid, control, silent);
    }

    fn set_script_animation(&self, spec: rustomium_bindings::compat::ScriptAnimationSpec) {
        let mut engine = self.engine.borrow_mut();
        let mut timeline = engine.timeline.borrow_mut();
        let anim = crate::animations::script_animation(&spec);
        timeline.set_script_animation(anim);
        drop(timeline);
        engine.invalidate_style();
    }

    fn remove_script_animation(&self, id: u64) {
        let mut engine = self.engine.borrow_mut();
        engine.timeline.borrow_mut().remove_script_animation(id);
        engine.invalidate_style();
    }

    fn frame_size(&self, dom: &Dom, document: NodeId, frame: NodeId) -> Option<(f64, f64)> {
        let r = self
            .engine
            .borrow_mut()
            .frame_content_box(dom, document, frame)?;
        Some((f64::from(r.width), f64::from(r.height)))
    }
}
