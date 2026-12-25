//! The engine side of form controls: interaction state kept with the
//! document's engine ([`UiState`]: focus, caret blink, open drop-down,
//! validation bubble), the element-state provider for `:focus`,
//! `:focus-visible`, `:checked`, `:valid`/`:invalid` and
//! `:placeholder-shown`, the layout hook giving widgets their natural size,
//! the paint hook drawing them ([`rustomium_forms::widget`]) and the
//! overlays drawn above the page (focus ring, drop-down popup, validation
//! bubble).
//!
//! User input handling lives in `renderer/forms_input.rs`.

use std::cell::RefCell;
use std::collections::HashMap;
use std::time::{Duration, Instant};

use rustomium_dom::{Dom, NodeId};
use rustomium_forms::widget::{self, PaintState, Popup};
use rustomium_forms::{owner, types, validity, value};
use rustomium_gfx::{CornerRadii, DisplayList, Rect as GRect, Shape, StrokeStyle};
use rustomium_layout::{
    BoxFragment, Fragment, FragmentTree, IntrinsicSizes, Point, Rect, Size, WidgetSize,
};
use rustomium_paint::WidgetPainter;
use rustomium_style::ComputedStyles;
use rustomium_style::computed::{ComputedValues, StyleLookup};
use rustomium_style::matching::{ConstraintValidity, ElementStateProvider};
use rustomium_text::FontContext;

use crate::element_state::ElementState;

/// Caret blink half-period.
pub(crate) const CARET_BLINK: Duration = Duration::from_millis(530);
/// How long a validation bubble stays up.
pub(crate) const BUBBLE_TIME: Duration = Duration::from_secs(5);

/// An open drop-down.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct OpenPopup {
    /// The `select`.
    pub(crate) select: NodeId,
    /// The highlighted row (pointer / keyboard).
    pub(crate) highlighted: Option<usize>,
    /// Row scroll offset.
    pub(crate) scroll: f32,
    /// Laid-out geometry of the last paint (for hit testing).
    pub(crate) geometry: Option<Popup>,
}

/// A validation message shown next to a control.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Bubble {
    pub(crate) element: NodeId,
    pub(crate) message: String,
    pub(crate) until: Instant,
}

/// A pointer drag in progress on a control.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum Drag {
    /// Selecting text in a text control.
    Text(NodeId),
    /// Moving a range thumb (with the value when the drag began).
    Range(NodeId, f64),
}

/// Form interaction state of one document.
#[derive(Debug, Clone)]
pub(crate) struct UiState {
    /// The focused element (mirrors `document.activeElement` for scripted
    /// pages; the only source of truth for pages without scripts).
    pub(crate) focused: Option<NodeId>,
    /// Whether the focused element shows a focus ring (`:focus-visible`).
    pub(crate) focus_visible: bool,
    /// When the caret last became visible (blink phase origin).
    pub(crate) caret_epoch: Instant,
    /// The value of the focused control when it got focus (for `change`).
    pub(crate) focus_value: Option<String>,
    /// The open drop-down.
    pub(crate) popup: Option<OpenPopup>,
    /// The validation bubble.
    pub(crate) bubble: Option<Bubble>,
    /// Drag in progress.
    pub(crate) drag: Option<Drag>,
    /// `autofocus` was processed.
    pub(crate) autofocus_done: bool,
    /// The caret blink phase of the last paint.
    pub(crate) painted_caret: Option<bool>,
    /// The "takes keys" state last reported to the browser.
    pub(crate) reported_takes_keys: bool,
    /// The focus of a page without scripts (the source of truth there;
    /// [`UiState::focused`] mirrors it after a sync).
    pub(crate) static_focus: Option<NodeId>,
    /// The `<video controls>` the pointer left, and until when its control
    /// bar keeps showing.
    pub(crate) media_linger: Option<(NodeId, Instant)>,
}

impl Default for UiState {
    fn default() -> Self {
        UiState {
            focused: None,
            focus_visible: false,
            caret_epoch: Instant::now(),
            focus_value: None,
            popup: None,
            bubble: None,
            drag: None,
            autofocus_done: false,
            painted_caret: None,
            reported_takes_keys: false,
            static_focus: None,
            media_linger: None,
        }
    }
}

impl UiState {
    /// Whether the caret is in its visible blink phase.
    pub(crate) fn caret_on(&self, now: Instant) -> bool {
        let n =
            now.saturating_duration_since(self.caret_epoch).as_millis() / CARET_BLINK.as_millis();
        n.is_multiple_of(2)
    }

    /// When the caret blink phase changes next (if a text control is
    /// focused).
    pub(crate) fn next_blink(&self, dom: &Dom, now: Instant) -> Option<Instant> {
        let f = self.focused.filter(|&f| dom.contains(f))?;
        if !types::is_text_control(dom, f) {
            return None;
        }
        let elapsed = now.saturating_duration_since(self.caret_epoch);
        let periods = elapsed.as_millis() / CARET_BLINK.as_millis() + 1;
        Some(self.caret_epoch + CARET_BLINK * periods as u32)
    }

    /// Restarts the blink (the caret moved or the control got focus).
    pub(crate) fn reset_caret(&mut self) {
        self.caret_epoch = Instant::now();
    }
}

// ------------------------------------------------------------ style state

/// Dynamic element state for selector matching: the hover / active state
/// tracked by the renderer plus the form state.
#[derive(Debug)]
pub(crate) struct FormElementState<'a> {
    pub(crate) base: &'a ElementState,
    pub(crate) dom: &'a Dom,
    pub(crate) ui: &'a UiState,
    /// The visited links (see `Engine::visited_links`).
    pub(crate) visited: &'a std::collections::HashSet<String>,
}

impl ElementStateProvider for FormElementState<'_> {
    fn hovered(&self) -> Option<NodeId> {
        self.base.hovered()
    }
    fn visited(&self, el: NodeId) -> bool {
        let d = self.dom;
        if self.visited.is_empty() || !d.contains(el) {
            return false;
        }
        let Some(href) = d.get_attribute(el, "href") else {
            return false;
        };
        let doc = d.node_document(el);
        d.document_data(doc)
            .and_then(|data| data.url.as_deref())
            .and_then(|base| rustomium_url::Url::parse(base).ok()?.join(href.trim()).ok())
            .is_some_and(|u| self.visited.contains(&u.href()))
    }
    fn active(&self) -> Option<NodeId> {
        self.base.active()
    }
    fn focused(&self) -> Option<NodeId> {
        self.ui.focused
    }
    fn focus_visible(&self) -> bool {
        self.ui.focus_visible
    }
    fn checked(&self, el: NodeId) -> Option<bool> {
        let d = self.dom;
        if !d.contains(el) {
            return None;
        }
        match types::html_name(d, el)? {
            "input" => match types::input_type(d, el) {
                types::InputType::Checkbox | types::InputType::Radio => Some(value::checked(d, el)),
                _ => Some(false),
            },
            "option" => Some(value::option_selected(d, el)),
            _ => None,
        }
    }
    fn validity(&self, el: NodeId) -> Option<ConstraintValidity> {
        let d = self.dom;
        if !d.contains(el) {
            return Some(ConstraintValidity::NotApplicable);
        }
        let name = types::html_name(d, el);
        if matches!(name, Some("form" | "fieldset")) {
            return Some(if validity::container_invalid(d, el) {
                ConstraintValidity::Invalid
            } else {
                ConstraintValidity::Valid
            });
        }
        if !types::is_submittable(d, el) || !owner::will_validate(d, el) {
            return Some(ConstraintValidity::NotApplicable);
        }
        Some(if validity::validity(d, el).valid() {
            ConstraintValidity::Valid
        } else {
            ConstraintValidity::Invalid
        })
    }
    fn placeholder_shown(&self, el: NodeId) -> Option<bool> {
        let d = self.dom;
        if !d.contains(el) || !d.has_attribute(el, "placeholder") {
            return None;
        }
        match types::html_name(d, el)? {
            "input" if types::input_type(d, el).placeholder_applies() => {
                Some(value::raw_value(d, el).is_empty())
            }
            "textarea" => Some(value::raw_value(d, el).is_empty()),
            _ => Some(false),
        }
    }
}

// ------------------------------------------------------------ layout hook

/// The natural size of `n`'s widget with its current styles, if it has
/// one (and the values it was measured with).
fn measure_widget(
    dom: &Dom,
    n: NodeId,
    styles: &ComputedStyles,
    fonts: &mut FontContext,
) -> Option<(WidgetSize, std::sync::Arc<ComputedValues>)> {
    let w = widget::widget_for(dom, n)?;
    // `<video controls>` lays out as a video; its bar is painted over it.
    if widget::is_video_controls(dom, n) {
        return None;
    }
    let es = styles.element_styles(n)?;
    rustomium_base::stats::count("layout.widgets_measured");
    let m = widget::measure(dom, n, w, &es.primary, fonts);
    Some((
        WidgetSize {
            size: Size::new(m.width, m.height),
            baseline: m.baseline,
        },
        es.primary.clone(),
    ))
}

/// `root` and its descendants, those in shadow trees too.
pub(crate) fn with_shadow_trees(dom: &Dom, root: NodeId) -> Box<dyn Iterator<Item = NodeId> + '_> {
    if dom.has_shadow_roots() {
        Box::new(dom.shadow_including_descendants(root).into_iter())
    } else {
        Box::new(dom.descendants(root))
    }
}

/// Natural sizes of the widgets of a document (measured after style
/// resolution, before layout), every one measured again.
pub(crate) fn measure_widgets(
    dom: &Dom,
    document: NodeId,
    styles: &ComputedStyles,
    fonts: &mut FontContext,
) -> HashMap<NodeId, WidgetSize> {
    let mut out = HashMap::new();
    if !dom.contains(document) {
        return out;
    }
    rustomium_base::stats::count("layout.widget_walks");
    for n in with_shadow_trees(dom, document) {
        if let Some((size, _)) = measure_widget(dom, n, styles, fonts) {
            out.insert(n, size);
        }
    }
    out
}

/// The widget sizes of the last layout pass, measured again only where
/// they may have changed: the widgets that a DOM change since may have
/// reached (the changed node or an ancestor of it; the widgets inside
/// inserted subtrees), those whose styles are other values, and the
/// elements whose styles were set since (from the styles' journal). Every
/// widget is measured again when the document, the fonts or the change
/// log say nothing better is known.
#[derive(Debug, Default)]
pub(crate) struct WidgetCache {
    document: Option<NodeId>,
    dom_version: u64,
    styles_epoch: Option<u64>,
    font_generation: u64,
    sizes: HashMap<NodeId, WidgetSize>,
    /// The values each widget was measured with.
    measured_with: HashMap<NodeId, std::sync::Arc<ComputedValues>>,
    /// Bumped whenever a size changes, comes or goes.
    version: u64,
    /// The `field-sizing: content` controls and the text they were
    /// measured with (their size follows their value, which the DOM's
    /// change log does not record).
    content_sized: HashMap<NodeId, String>,
}

impl WidgetCache {
    /// Most DOM changes looked at one by one (more: everything again).
    const MAX_CHANGES: usize = 4096;

    /// The sizes of the widgets of `document` with `styles`.
    pub(crate) fn update(
        &mut self,
        dom: &Dom,
        document: NodeId,
        styles: &ComputedStyles,
        fonts: &mut FontContext,
    ) {
        let epoch = styles.styles_epoch();
        let generation = fonts.generation();
        let dirty = self.dirty(dom, document, styles, generation);
        match dirty {
            None => {
                self.version += 1;
                self.sizes.clear();
                self.measured_with.clear();
                if dom.contains(document) {
                    rustomium_base::stats::count("layout.widget_walks");
                    for n in with_shadow_trees(dom, document) {
                        if let Some((size, values)) = measure_widget(dom, n, styles, fonts) {
                            self.sizes.insert(n, size);
                            self.measured_with.insert(n, values);
                        }
                    }
                }
            }
            Some(dirty) => {
                for n in dirty {
                    match measure_widget(dom, n, styles, fonts) {
                        Some((size, values)) => {
                            if self.sizes.insert(n, size) != Some(size) {
                                self.version += 1;
                            }
                            self.measured_with.insert(n, values);
                        }
                        None => {
                            if self.sizes.remove(&n).is_some() {
                                self.version += 1;
                            }
                            self.measured_with.remove(&n);
                        }
                    }
                }
            }
        }
        self.document = Some(document);
        self.dom_version = dom.version();
        self.styles_epoch = epoch;
        self.font_generation = generation;
        self.content_sized = self
            .measured_with
            .iter()
            .filter(|(_, v)| v.field_sizing == rustomium_style::ui::FieldSizing::Content)
            .map(|(&n, _)| (n, content_text(dom, n)))
            .collect();
    }

    /// Notes the `field-sizing: content` controls among `sizes` (a full
    /// measurement, without the cache).
    pub(crate) fn remember_content_sized(
        &mut self,
        dom: &Dom,
        sizes: &HashMap<NodeId, WidgetSize>,
        styles: &ComputedStyles,
    ) {
        self.content_sized = sizes
            .keys()
            .filter(|&&n| {
                styles.element_styles(n).is_some_and(|es| {
                    es.primary.field_sizing == rustomium_style::ui::FieldSizing::Content
                })
            })
            .map(|&n| (n, content_text(dom, n)))
            .collect();
    }

    /// Whether a `field-sizing: content` control's value (or placeholder)
    /// changed since it was measured.
    pub(crate) fn content_changed(&self, dom: &Dom) -> bool {
        self.content_sized
            .iter()
            .any(|(&n, t)| dom.contains(n) && content_text(dom, n) != *t)
    }

    /// The sizes of the last [`WidgetCache::update`].
    pub(crate) fn sizes(&self) -> &HashMap<NodeId, WidgetSize> {
        &self.sizes
    }

    /// Bumped whenever a size changes, comes or goes.
    pub(crate) fn version(&self) -> u64 {
        self.version
    }

    /// The elements to measure again (`None`: all of them).
    fn dirty(
        &mut self,
        dom: &Dom,
        document: NodeId,
        styles: &ComputedStyles,
        generation: u64,
    ) -> Option<Vec<NodeId>> {
        if self.document != Some(document)
            || self.font_generation != generation
            || !dom.contains(document)
        {
            return None;
        }
        let changes = dom.changes_since(self.dom_version)?;
        if changes.len() > Self::MAX_CHANGES {
            return None;
        }
        let touched = styles.touched_since(self.styles_epoch?)?;
        let content_changed: Vec<NodeId> = self
            .content_sized
            .iter()
            .filter(|(n, t)| dom.contains(**n) && content_text(dom, **n) != **t)
            .map(|(n, _)| *n)
            .collect();
        // (In this document's trees, as the full walk: not another document
        // of the arena.)
        let in_document = |n: NodeId| dom.contains(n) && dom.shadow_including_root(n) == document;
        let mut out: Vec<NodeId> = Vec::new();
        let mut seen = rustomium_dom::NodeSet::default();
        let mut up = rustomium_dom::NodeSet::default();
        let mut down = rustomium_dom::NodeSet::default();
        let is_widget =
            |n: NodeId| self.sizes.contains_key(&n) || widget::widget_for(dom, n).is_some();
        let mut add = |n: NodeId, out: &mut Vec<NodeId>| {
            if seen.insert(n) {
                out.push(n);
            }
        };
        for &(_, change) in changes {
            let node = match change {
                rustomium_dom::DomChange::Data(n)
                | rustomium_dom::DomChange::Children(n)
                | rustomium_dom::DomChange::Inserted(n) => n,
                rustomium_dom::DomChange::Removed { parent, .. } => parent,
            };
            if !dom.contains(node) {
                continue;
            }
            // (A widget's size reads its subtree: options and their text.
            // Each node is looked at once: a walk stops where an earlier
            // one went up.)
            let mut at = Some(node);
            while let Some(a) = at {
                if !up.insert(a) {
                    break;
                }
                if is_widget(a) {
                    add(a, &mut out);
                }
                at = dom.parent(a);
            }
            if let rustomium_dom::DomChange::Inserted(n) = change {
                for d in with_shadow_trees(dom, n) {
                    if down.insert(d) && is_widget(d) {
                        add(d, &mut out);
                    }
                }
            }
        }
        for n in content_changed {
            add(n, &mut out);
        }
        for n in touched {
            if dom.contains(n)
                && (self.sizes.contains_key(&n) || widget::widget_for(dom, n).is_some())
            {
                add(n, &mut out);
            }
        }
        // Widgets measured with other values, or gone (removed elements
        // may keep their node, and their styles until the next restyle).
        for (&n, values) in &self.measured_with {
            let current = dom.contains(n).then(|| styles.element_styles(n)).flatten();
            if current.is_none_or(|es| !std::sync::Arc::ptr_eq(&es.primary, values))
                || !in_document(n)
            {
                add(n, &mut out);
            }
        }
        // (Only this document's widgets are kept.)
        let (keep, gone): (Vec<NodeId>, Vec<NodeId>) =
            out.into_iter().partition(|&n| in_document(n));
        for n in gone {
            if self.sizes.remove(&n).is_some() {
                self.version += 1;
            }
            self.measured_with.remove(&n);
        }
        Some(keep)
    }
}

/// What a `field-sizing: content` control's size follows.
fn content_text(dom: &Dom, n: NodeId) -> String {
    let mut s = value::raw_value(dom, n);
    if s.is_empty() {
        s.push('\u{0}');
        s.push_str(dom.get_attribute(n, "placeholder").unwrap_or(""));
    }
    s
}

/// The layout hooks: image sizes from the engine plus widget sizes and
/// the natural sizes of videos.
pub(crate) struct LayoutHooks<'a> {
    pub(crate) base: &'a dyn IntrinsicSizes,
    pub(crate) widgets: &'a HashMap<NodeId, WidgetSize>,
    pub(crate) dom: &'a Dom,
    /// The frame elements showing a document (frame, document).
    pub(crate) frames: &'a [(NodeId, NodeId)],
    /// See [`IntrinsicSizes::epoch`] and
    /// [`IntrinsicSizes::epoch_without_widgets`].
    pub(crate) epochs: Option<(u64, u64)>,
}

impl IntrinsicSizes for LayoutHooks<'_> {
    fn epoch(&self) -> Option<u64> {
        self.epochs.map(|e| e.0)
    }

    fn epoch_without_widgets(&self) -> Option<u64> {
        self.epochs.map(|e| e.1)
    }

    fn natural_dimensions(&self, node: NodeId) -> Option<rustomium_layout::NaturalDimensions> {
        // A `<video>` (HTML §4.8.8): the poster frame's size while it
        // shows the poster (the engine's image for it), else the video's,
        // else none (300×150).
        if let Some(ui) = video_ui(self.dom, node) {
            let poster = self.base.natural_dimensions(node);
            let video = (ui.video.0 > 0 && ui.video.1 > 0).then(|| {
                rustomium_layout::NaturalDimensions::from_size(Size::new(
                    ui.video.0 as f32,
                    ui.video.1 as f32,
                ))
            });
            return match (poster, video) {
                (Some(p), _) if ui.poster => Some(p),
                (p, v) => v.or(p),
            };
        }
        self.base.natural_dimensions(node)
    }

    fn intrinsic_size(&self, node: NodeId) -> Option<Size> {
        self.base.intrinsic_size(node)
    }
    fn widget(&self, node: NodeId) -> Option<WidgetSize> {
        self.widgets.get(&node).copied()
    }
    fn embeds_document(&self, node: NodeId) -> bool {
        self.frames.iter().any(|&(f, _)| f == node)
    }
}

/// The [`IntrinsicSizes::epoch`] of the layout hooks, and the
/// [`IntrinsicSizes::epoch_without_widgets`]: image sizes change
/// only with the engine's layout generation (`Engine::invalidate_layout`,
/// `Engine::invalidate_replaced_sizes`),
/// widget sizes with the cache's version, videos' with their control
/// state (a logged DOM change of the element).
pub(crate) fn hooks_epochs(
    layout_generation: u64,
    widgets_version: u64,
    frames: &[(NodeId, NodeId)],
) -> (u64, u64) {
    use std::hash::{Hash, Hasher};
    let mut h = std::hash::DefaultHasher::new();
    (layout_generation, frames).hash(&mut h);
    let naturals = h.finish();
    widgets_version.hash(&mut h);
    (h.finish(), naturals)
}

// ------------------------------------------------------------ videos

/// The media state of `node` if it is a `<video>` whose element runs in
/// a script realm (without scripts, a video shows its poster only).
pub(crate) fn video_ui(dom: &Dom, node: NodeId) -> Option<rustomium_dom::forms::MediaUi> {
    if !dom.is_html_element(node, "video") {
        return None;
    }
    dom.control_state(node).and_then(|s| s.media)
}

/// How the `<video>` `node` paints (for [`rustomium_paint::ImageProvider`]).
pub(crate) fn video_paint(dom: &Dom, node: NodeId) -> Option<rustomium_paint::VideoPaint> {
    if !dom.is_html_element(node, "video") {
        return None;
    }
    let ui = dom.control_state(node).and_then(|s| s.media);
    Some(match ui {
        Some(ui) => rustomium_paint::VideoPaint {
            player: ui.player,
            natural: ui.video,
            poster: ui.poster,
        },
        None => rustomium_paint::VideoPaint {
            player: 0,
            natural: (0, 0),
            poster: true,
        },
    })
}

// ------------------------------------------------------------ paint hook

/// Paints widgets with the document's form state.
pub(crate) struct Painter<'a> {
    pub(crate) dom: &'a Dom,
    pub(crate) fonts: &'a RefCell<FontContext>,
    pub(crate) state: PaintState,
}

impl WidgetPainter for Painter<'_> {
    fn paint_widget(
        &self,
        node: NodeId,
        style: &ComputedValues,
        border_box: GRect,
        content_box: GRect,
        list: &mut DisplayList,
    ) -> bool {
        if !self.dom.contains(node) {
            return false;
        }
        let mut fonts = self.fonts.borrow_mut();
        widget::paint(
            self.dom,
            node,
            style,
            border_box,
            content_box,
            &self.state,
            &mut fonts,
            list,
        )
    }
}

/// The paint state for the current UI state.
pub(crate) fn paint_state(ui: &UiState, base: &ElementState, prefers_dark: bool) -> PaintState {
    PaintState {
        focused: ui.focused,
        focus_visible: ui.focus_visible,
        caret_on: ui.caret_on(Instant::now()),
        hovered: base.hover,
        active: base.active,
        open_select: ui.popup.as_ref().map(|p| p.select),
        prefers_dark,
        media_linger: ui
            .media_linger
            .filter(|&(_, until)| Instant::now() < until)
            .map(|(n, _)| n),
    }
}

/// How long a playing video's control bar keeps showing after the pointer
/// left it.
pub(crate) const MEDIA_LINGER: Duration = Duration::from_secs(2);

// ------------------------------------------------------------ geometry

/// The first box fragment of `node` with its absolute border box.
pub(crate) fn find_box(tree: &FragmentTree, node: NodeId) -> Option<(&BoxFragment, Rect)> {
    let mut stack: Vec<(&Fragment, Point)> = tree
        .root
        .children
        .iter()
        .rev()
        .map(|c| (c, Point::ZERO))
        .collect();
    while let Some((frag, origin)) = stack.pop() {
        let abs = frag.rect().translate(origin.x, origin.y);
        if let Fragment::Box(b) = frag
            && b.node == Some(node)
            && b.pseudo.is_none()
        {
            return Some((b, abs));
        }
        for c in frag.children().iter().rev() {
            stack.push((c, abs.origin()));
        }
    }
    None
}

/// The content box of a box fragment at `abs`.
pub(crate) fn content_box(b: &BoxFragment, abs: Rect) -> Rect {
    Rect::new(
        abs.x + b.border.left + b.padding.left,
        abs.y + b.border.top + b.padding.top,
        (abs.width - b.border.left - b.border.right - b.padding.left - b.padding.right).max(0.0),
        (abs.height - b.border.top - b.border.bottom - b.padding.top - b.padding.bottom).max(0.0),
    )
}

fn grect(r: Rect) -> GRect {
    GRect::new(r.x, r.y, r.x + r.width, r.y + r.height)
}

/// Lays out the text of a text control (for hit testing and scrolling).
pub(crate) fn text_layout(
    dom: &Dom,
    tree: &FragmentTree,
    el: NodeId,
    fonts: &mut FontContext,
) -> Option<(widget::TextLayout, Rect)> {
    let w = widget::widget_for(dom, el).filter(|w| w.is_text())?;
    let (b, abs) = find_box(tree, el)?;
    let c = content_box(b, abs);
    let style = b.style.clone();
    Some((
        widget::text_layout(dom, el, w, &style, c.width, c.height, fonts),
        c,
    ))
}

// ------------------------------------------------------------ overlays

/// Paints the overlays above the page: the focus ring of the focused
/// element, the open drop-down and the validation bubble.
#[allow(clippy::too_many_arguments)]
pub(crate) fn paint_overlays(
    dom: &Dom,
    tree: &FragmentTree,
    ui: &mut UiState,
    prefers_dark: bool,
    viewport: Rect,
    fonts: &mut FontContext,
    list: &mut DisplayList,
) {
    ui.painted_caret = Some(ui.caret_on(Instant::now()));
    if let Some(f) = ui.focused.filter(|&f| dom.contains(f))
        && ui.focus_visible
        && let Some((b, abs)) = find_box(tree, f)
        // `outline: none` (or any non-auto outline, painted with the box)
        // replaces the focus ring.
        && b.style.outline.style == rustomium_style::outline::OutlineStyle::Auto
    {
        let pal = widget::palette(&b.style, prefers_dark);
        let ring = if pal.dark {
            rustomium_gfx::Color::rgb(0xff, 0xff, 0xff)
        } else {
            rustomium_gfx::Color::rgb(0x10, 0x10, 0x10)
        };
        let r = grect(abs).inflate(1.0, 1.0);
        let radius = b.style.border_radius.top_left.0.px.max(0.0) + 1.0;
        list.stroke(
            Shape::RoundedRect(r, CornerRadii::uniform(radius)),
            ring,
            StrokeStyle::new(2.0),
        );
    }
    if let Some(p) = ui.popup.as_mut() {
        if dom.contains(p.select)
            && let Some((b, abs)) = find_box(tree, p.select)
        {
            let style = b.style.clone();
            let geo = widget::popup_layout(
                dom,
                p.select,
                &style,
                grect(abs),
                grect(viewport),
                p.scroll,
                fonts,
            );
            p.scroll = geo.scroll;
            widget::paint_popup(
                dom,
                p.select,
                &style,
                &geo,
                p.highlighted,
                prefers_dark,
                fonts,
                list,
            );
            p.geometry = Some(geo);
        } else {
            ui.popup = None;
        }
    }
    if let Some(bubble) = ui.bubble.clone() {
        if Instant::now() >= bubble.until || !dom.contains(bubble.element) {
            ui.bubble = None;
        } else if let Some((_, abs)) = find_box(tree, bubble.element) {
            widget::paint_validation_bubble(&bubble.message, grect(abs), prefers_dark, fonts, list);
        }
    }
}
