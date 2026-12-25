//! Box tree construction from the DOM and computed styles.
//!
//! - CSS Display 3 §2 (box generation): <https://drafts.csswg.org/css-display-3/#box-generation>
//! - CSS 2 §9.2.1.1 (anonymous block boxes): <https://www.w3.org/TR/CSS2/visuren.html#anonymous-block-level>
//! - CSS Lists 3 (markers): <https://drafts.csswg.org/css-lists-3/#markers>
//! - CSS Pseudo 4 (`::before`/`::after`): <https://drafts.csswg.org/css-pseudo-4/#generated-content>
//!
//! - CSS Flexbox 1 §4 (flex items): <https://www.w3.org/TR/css-flexbox-1/#flex-items>
//! - CSS 2 §17.2.1 (anonymous table objects): <https://www.w3.org/TR/CSS2/tables.html#anonymous-boxes>
//!   and CSS Tables 3 §3.5 (fixup): <https://www.w3.org/TR/css-tables-3/#fixup>
//!
//! Simplifications (documented gaps):
//! - Elements nested deeper than [`MAX_DEPTH`] are flattened: their text is
//!   laid out inline in the box of the ancestor at the limit. This keeps
//!   layout recursion bounded on pathological documents.

use std::sync::Arc;

use rustomium_dom::{Dom, Namespace, NodeData, NodeId};
use rustomium_style::computed::{
    ComputedValues, Content, ContentItem, Display, DisplayInside, DisplayInternal, DisplayOutside,
    ElementStyles, Float, ListStylePosition, ListStyleType, Position, Rgba, StyleLookup,
    TextDecorationLine, TextDecorationStyle, WhiteSpaceCollapse,
};

use crate::geom::Size;

mod counters;
mod partial;

use partial::{Dirty, Memo, Memos, NO_BOX};
pub(crate) use partial::{Plan, PlanInfo};

/// Maximum box nesting depth; deeper elements are flattened into their
/// ancestor at the limit (see module docs).
pub const MAX_DEPTH: usize = 160;

/// Index of a box in a [`BoxTree`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct BoxId(u32);

impl BoxId {
    /// The index into the tree's box arena.
    pub fn index(self) -> usize {
        self.0 as usize
    }
}

/// Which generated pseudo-element a box belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PseudoElement {
    /// `::before`.
    Before,
    /// `::after`.
    After,
    /// `::marker`.
    Marker,
    /// `::backdrop` (of a top-layer element).
    Backdrop,
}

/// Kind of replaced content.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReplacedKind {
    /// `<img>`.
    Image,
    /// `<canvas>`.
    Canvas,
    /// `<video>`.
    Video,
    /// `<iframe>`, `<embed>`, `<object>`.
    Embedded,
    /// An `<svg>` root inside HTML.
    Svg,
    /// A form control drawn by the embedder (`input`, `select`,
    /// `textarea`, `progress`, `meter`); see [`IntrinsicSizes::widget`].
    Widget,
}

/// A replaced element's sizing inputs.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Replaced {
    /// What is being replaced.
    pub kind: ReplacedKind,
    /// Natural size from the [`IntrinsicSizes`] hook (e.g. decoded image size).
    pub intrinsic: Option<Size>,
    /// The `width` attribute, if a valid non-negative number.
    pub attr_width: Option<f32>,
    /// The `height` attribute, if a valid non-negative number.
    pub attr_height: Option<f32>,
    /// Widgets: the baseline offset from the top of the content box at
    /// the natural height (`None`: the bottom margin edge).
    pub baseline: Option<f32>,
    /// A natural aspect ratio (width / height) without natural dimensions
    /// (e.g. an SVG image with only a `viewBox`), from
    /// [`IntrinsicSizes::natural_dimensions`]. `intrinsic` is `None` then.
    pub natural_ratio: Option<f32>,
    /// CSS `aspect-ratio` does not apply (`<audio controls>`: its control
    /// bar keeps its natural height, as in other engines).
    pub ignores_aspect_ratio: bool,
}

/// The natural dimensions of replaced content (CSS Images 3 §4.1): any of
/// width, height and aspect ratio may be missing.
///
/// <https://www.w3.org/TR/css-images-3/#natural-dimensions>
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct NaturalDimensions {
    /// Natural width in CSS px.
    pub width: Option<f32>,
    /// Natural height in CSS px.
    pub height: Option<f32>,
    /// Natural aspect ratio (width / height).
    pub ratio: Option<f32>,
}

impl NaturalDimensions {
    /// Dimensions of content with a natural size (and the ratio it implies).
    pub fn from_size(size: Size) -> Self {
        NaturalDimensions {
            width: Some(size.width),
            height: Some(size.height),
            ratio: (size.width > 0.0 && size.height > 0.0).then(|| size.width / size.height),
        }
    }

    /// Content with only a natural aspect ratio (`width / height`).
    pub fn ratio_only(ratio: f32) -> Self {
        NaturalDimensions {
            width: None,
            height: None,
            ratio: (ratio.is_finite() && ratio > 0.0).then_some(ratio),
        }
    }
}

/// The natural content size and baseline of a form-control widget.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct WidgetSize {
    /// Natural content-box size.
    pub size: Size,
    /// Baseline offset from the content-box top (`None`: no baseline; the
    /// box sits on the line's baseline with its bottom margin edge).
    pub baseline: Option<f32>,
}

/// Hook for natural sizes of replaced content (images decode later).
pub trait IntrinsicSizes {
    /// The natural size of the replaced element `node`, if known.
    fn intrinsic_size(&self, node: NodeId) -> Option<Size>;

    /// The full natural dimensions of `node`, which may be a ratio without
    /// a size (an SVG image with only a `viewBox`). The default derives
    /// them from [`IntrinsicSizes::intrinsic_size`]; embedders override it
    /// to report ratio-only content (and wrappers must forward it).
    fn natural_dimensions(&self, node: NodeId) -> Option<NaturalDimensions> {
        self.intrinsic_size(node).map(NaturalDimensions::from_size)
    }

    /// If `node` is a form control the embedder draws itself, its natural
    /// size: it becomes a [`ReplacedKind::Widget`] box (its children are
    /// not rendered) painted through the paint crate's widget hook.
    fn widget(&self, _node: NodeId) -> Option<WidgetSize> {
        None
    }

    /// Whether the `<object>` element `node` shows a nested document: it is
    /// then an embedded box like an `<iframe>` (its children, the fallback
    /// content, are not rendered).
    fn embeds_document(&self, _node: NodeId) -> bool {
        false
    }

    /// An identity of every answer above: while it stays the same (and
    /// the DOM gives no reason), a replaced box keeps its sizes, and an
    /// incremental pass does not ask for them again. The embedder must
    /// give a new one whenever any answer for any node may differ. `None`
    /// (the default): always ask.
    fn epoch(&self) -> Option<u64> {
        None
    }

    /// [`IntrinsicSizes::epoch`] leaving the sizes of widgets out: while it
    /// stays the same, only [`IntrinsicSizes::widget`] answers may differ,
    /// in the size of a node that is a widget before and after (one that
    /// becomes a widget or no longer is one had a DOM change).
    fn epoch_without_widgets(&self) -> Option<u64> {
        None
    }
}

/// A text decoration that applies to text in a box (propagated from the
/// decorating box per CSS Text Decoration 3 §2).
///
/// <https://drafts.csswg.org/css-text-decor-3/#line-decoration>
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TextDecoration {
    /// Which lines.
    pub line: TextDecorationLine,
    /// Line style.
    pub style: TextDecorationStyle,
    /// Line colour.
    pub color: Rgba,
}

/// What a box is.
#[derive(Debug, Clone, PartialEq)]
pub enum BoxKind {
    /// A block container whose children are all block-level (or out-of-flow).
    BlockFlow,
    /// A block container establishing an inline formatting context: its
    /// children are inline-level (or out-of-flow).
    InlineFlow,
    /// A non-atomic inline box (`display: inline`).
    Inline,
    /// A run of text (raw DOM text; white-space processing happens in inline layout).
    Text(Arc<str>),
    /// A forced line break (`<br>`).
    LineBreak,
    /// A replaced element.
    Replaced(Replaced),
    /// A grid container; every child is a grid item (block-level box) or
    /// out-of-flow (CSS Grid 2 §6).
    Grid,
    /// A flex container; every child is a flex item (block-level box) or
    /// out-of-flow.
    Flex,
    /// A table box. Children, after anonymous-object fixup: captions
    /// (block containers with `display: table-caption`), column groups,
    /// columns, row groups and rows.
    Table,
    /// `table-row-group` / `table-header-group` / `table-footer-group`
    /// (children are rows).
    TableRowGroup,
    /// `table-row` (children are cells: block containers with
    /// `display: table-cell`).
    TableRow,
    /// `table-column-group` (children are columns).
    TableColumnGroup,
    /// `table-column`.
    TableColumn,
}

/// One box of the box tree.
#[derive(Debug, Clone)]
pub struct LayoutBox {
    /// What the box is.
    pub kind: BoxKind,
    /// The generating DOM node (`None` for anonymous boxes). Text boxes
    /// carry the text node; pseudo-element boxes carry the originating element.
    pub node: Option<NodeId>,
    /// The pseudo-element this box was generated for.
    pub pseudo: Option<PseudoElement>,
    /// Computed values (text boxes use their parent's).
    pub style: Arc<ComputedValues>,
    /// Child boxes in tree order.
    pub children: Vec<BoxId>,
    /// Decorations painted on text directly inside this box.
    pub decorations: Arc<[TextDecoration]>,
    /// For inline boxes split around blocks: whether this part holds the
    /// inline-start edge (margin/border/padding).
    pub first_part: bool,
    /// Whether this part holds the inline-end edge.
    pub last_part: bool,
    /// Table cells: the number of columns spanned (HTML `colspan`);
    /// columns and column groups: the number of columns (`span`). 1 otherwise.
    pub span: u32,
    /// Table cells: the number of rows spanned (HTML `rowspan`; 0 spans to
    /// the end of the row group). 1 otherwise.
    pub row_span: u32,
    /// `<fieldset>`: its rendered legend (laid out in the top border,
    /// HTML Rendering §15.3.12).
    pub rendered_legend: Option<NodeId>,
    /// The box of an HTML `<button>` (its `auto` width fits its contents,
    /// which it centres vertically).
    pub is_button: bool,
}

impl LayoutBox {
    /// Whether the box is out of flow (floated or absolutely positioned).
    pub fn is_out_of_flow(&self) -> bool {
        is_out_of_flow(&self.style)
    }

    /// Whether the box is absolutely positioned (`absolute` or `fixed`).
    pub fn is_absolutely_positioned(&self) -> bool {
        matches!(self.style.position, Position::Absolute | Position::Fixed)
    }

    /// Whether the box is floated (and not absolutely positioned).
    pub fn is_float(&self) -> bool {
        self.style.float != Float::None && !self.is_absolutely_positioned()
    }

    /// Whether this is an atomic inline (inline-block, inline replaced element).
    pub fn is_atomic_inline(&self) -> bool {
        !self.is_out_of_flow()
            && matches!(
                self.kind,
                BoxKind::BlockFlow
                    | BoxKind::InlineFlow
                    | BoxKind::Replaced(_)
                    | BoxKind::Flex
                    | BoxKind::Grid
                    | BoxKind::Table
            )
            && (outer_is_inline(&self.style.display)
                || matches!(self.kind, BoxKind::Replaced(_))
                    && matches!(self.style.display, Display::Internal(_)))
    }

    /// Whether this box is an independent formatting context root that is
    /// laid out as a unit (block containers, flex
    /// containers and tables).
    pub fn is_formatting_root_kind(&self) -> bool {
        matches!(
            self.kind,
            BoxKind::BlockFlow
                | BoxKind::InlineFlow
                | BoxKind::Flex
                | BoxKind::Grid
                | BoxKind::Table
        )
    }

    /// Whether this box is a block container (`BlockFlow` or `InlineFlow`).
    pub fn is_block_container(&self) -> bool {
        matches!(self.kind, BoxKind::BlockFlow | BoxKind::InlineFlow)
    }
}

pub(crate) fn is_out_of_flow(style: &ComputedValues) -> bool {
    style.float != Float::None || matches!(style.position, Position::Absolute | Position::Fixed)
}

fn outer_is_inline(display: &Display) -> bool {
    matches!(
        display,
        Display::Normal {
            outside: DisplayOutside::Inline,
            ..
        }
    )
}

/// Bookkeeping of one arena slot.
#[derive(Debug, Clone, Copy)]
struct Slot {
    /// The slot holds a box.
    live: bool,
    /// The pass that created the box (see [`BoxTree::begin_pass`]).
    born: u32,
    /// The box or one of its descendants has a rendered legend.
    legend: bool,
    /// The box or one of its descendants has a vertical writing mode.
    vertical: bool,
    /// The pass that found the box in the tree (see
    /// [`BoxTree::release_orphans`]).
    seen: u32,
    /// The pass that took the box, kept from an earlier pass, from a memo
    /// (see [`BoxTree::splice`]).
    spliced: u32,
    /// A released box of the current pass: the kept box that took its
    /// place, or [`NO_BOX`].
    forward: u32,
}

/// The box tree of one document: an arena of boxes with stable ids.
///
/// A tree kept between layout passes (see the `incremental` module) is
/// updated in place: every pass adds its new boxes (`BoxTree::build_into`),
/// and the boxes that are no longer used are released, their slots being
/// reused by later boxes. A box that survives a pass keeps its id and is
/// never modified: it and its whole subtree are unchanged.
#[derive(Debug, Clone, Default)]
pub struct BoxTree {
    boxes: Vec<LayoutBox>,
    slots: Vec<Slot>,
    /// Released slots.
    free: Vec<u32>,
    /// The slots of the kept boxes the current pass released (they may
    /// hold new boxes).
    released: Vec<u32>,
    /// Number of boxes.
    live: usize,
    /// Number of boxes created in the current pass.
    fresh: usize,
    /// Boxes created in the current pass, released ones included.
    built: usize,
    /// The slots of the boxes created in the current pass (of a tree that
    /// is updated in passes).
    created: Vec<u32>,
    root: Option<BoxId>,
    /// The current pass (boxes of earlier passes are the kept ones).
    pass: u32,
    /// What released slots hold instead of their box's computed values.
    tombstone: Option<Arc<ComputedValues>>,
    /// What each element's boxes were built from (trees updated in
    /// passes; see the `partial` module).
    memo: Memos,
    /// The elements built in the current pass.
    recorded: Vec<NodeId>,
    /// The kept boxes the current pass took from memos.
    spliced: Vec<BoxId>,
    /// Number of elements whose items the current pass took from memos.
    memo_hits: usize,
    /// Number of memos after the last full build.
    memo_floor: usize,
    /// The last full build left memos.
    has_memos: bool,
    /// The embedder asked for a full build.
    rebuild: bool,
    /// Elements the next pass builds in any case (see
    /// [`crate::LayoutCache::rebuild_elements`]).
    requested: Vec<NodeId>,
    /// The document's counters, when it uses any, as of the last build.
    counters: Option<Arc<counters::CounterValues>>,
    /// What the tree was built from: the document, its root element, the
    /// version of the DOM, and whether the top layer had elements.
    document: Option<NodeId>,
    root_element: Option<NodeId>,
    dom_version: u64,
    top_layer: bool,
    /// The identity of the styles the tree was built from
    /// ([`StyleLookup::styles_epoch`]), and the elements whose memos
    /// [`BoxTree::plan`] looks at even when their styles were not touched
    /// since: volatile memos, replaced boxes (sizes from the embedder), and
    /// memos found dirty that the pass did not build again.
    styles_epoch: Option<u64>,
    watch: rustomium_dom::NodeSet,
    stale: rustomium_dom::NodeSet,
    /// The elements of `watch` with volatile memos or widgets.
    watch_widgets: rustomium_dom::NodeSet,
    /// The [`IntrinsicSizes::epoch`] of the hook of the last pass, and the
    /// [`IntrinsicSizes::epoch_without_widgets`].
    intrinsic_epoch: Option<u64>,
    natural_epoch: Option<u64>,
}

impl BoxTree {
    /// Builds the box tree of `document` (the root element's box is [`BoxTree::root`]).
    pub fn build(
        dom: &Dom,
        document: NodeId,
        styles: &dyn StyleLookup,
        intrinsic: Option<&dyn IntrinsicSizes>,
    ) -> BoxTree {
        Self::build_sized(dom, document, styles, intrinsic, 0)
    }

    /// [`BoxTree::build`] with room for `capacity` boxes (the size of the
    /// previous tree of the document, for relayouts).
    pub fn build_sized(
        dom: &Dom,
        document: NodeId,
        styles: &dyn StyleLookup,
        intrinsic: Option<&dyn IntrinsicSizes>,
        capacity: usize,
    ) -> BoxTree {
        let mut tree = BoxTree {
            boxes: Vec::with_capacity(capacity),
            slots: Vec::with_capacity(capacity),
            ..BoxTree::default()
        };
        tree.root = tree.build_into(dom, document, styles, intrinsic, None, false);
        tree
    }

    /// Adds the boxes of `document` to the arena and returns the root
    /// element's box, without making it the tree's root: the caller
    /// reconciles it with the current one (see the `incremental` module).
    /// With `dirty` (see [`BoxTree::plan`]), only the boxes of those
    /// elements are built: the others keep theirs. A full build leaves
    /// memos for later partial builds if `memos` is set.
    pub(crate) fn build_into(
        &mut self,
        dom: &Dom,
        document: NodeId,
        styles: &dyn StyleLookup,
        intrinsic: Option<&dyn IntrinsicSizes>,
        dirty: Option<&Dirty>,
        memos: bool,
    ) -> Option<BoxId> {
        if dirty.is_none() {
            self.clear_memos();
            self.has_memos = memos && self.pass > 0;
        }
        let memos = self.has_memos;
        let root_element = root_element_of(dom, document);
        match dirty {
            None => self.counters = counters::compute(dom, root_element, styles).map(Arc::new),
            Some(d) => {
                if let Some(c) = d.counters() {
                    self.counters = Some(c.clone());
                }
            }
        }
        let counters = self.counters.clone();
        let mut builder = Builder {
            dom,
            styles,
            intrinsic,
            tree: self,
            no_decor: Arc::from([]),
            dirty,
            memos,
            root_element,
            forced: 0,
            volatile: false,
            list_step: None,
            counters,
        };
        let mut root_box = None;
        if let Some(root) = root_element {
            let empty: Arc<[TextDecoration]> = Arc::from([]);
            let mut markers = Vec::new();
            let mut counter = ListCounter::default();
            let items = builder.element_items(root, 0, &empty, &mut markers, &mut counter);
            root_box = match items.as_slice() {
                [Item::Block(id)] | [Item::OutOfFlow(id)] => Some(*id),
                [] => None,
                _ => {
                    // The cascade blockifies the root; be robust if it did not.
                    let style = builder
                        .styles
                        .element_styles(root)
                        .map(|s| s.primary.clone())
                        .unwrap_or_else(|| Arc::new(ComputedValues::initial()));
                    let mut anon = ComputedValues::inherited_from(&style);
                    anon.display = Display::BLOCK;
                    let anon = Arc::new(anon);
                    let items = builder.wrap_table_parts(items.into_vec(), &anon, &empty, false);
                    Some(builder.finish_container(None, None, anon, items, &empty))
                }
            };
            if let Some(root_box) = root_box {
                builder.top_layer_boxes(root, root_box, &mut markers, &mut counter);
            }
        }
        root_box
    }

    /// The root element's box (`None` for an empty document).
    pub fn root(&self) -> Option<BoxId> {
        self.root
    }

    pub(crate) fn set_root(&mut self, root: Option<BoxId>) {
        self.root = root;
    }

    /// The box with id `id`.
    pub fn get(&self, id: BoxId) -> &LayoutBox {
        debug_assert!(self.slots[id.index()].live, "released box {id:?}");
        &self.boxes[id.index()]
    }

    /// Whether a box of the tree satisfies `f` (a scan of the arena, in
    /// slot order: cheaper than a walk from the root, which reaches the
    /// same boxes).
    pub(crate) fn any_box(&self, mut f: impl FnMut(&LayoutBox) -> bool) -> bool {
        self.boxes
            .iter()
            .zip(&self.slots)
            .any(|(b, s)| s.live && f(b))
    }

    pub(crate) fn get_mut(&mut self, id: BoxId) -> &mut LayoutBox {
        debug_assert!(self.slots[id.index()].live, "released box {id:?}");
        &mut self.boxes[id.index()]
    }

    /// Estimated heap bytes of the arena: boxes, slots and child lists
    /// (computed values and decorations are shared, not counted).
    pub(crate) fn arena_bytes(&self) -> usize {
        self.boxes.capacity() * size_of::<LayoutBox>()
            + self.slots.capacity() * size_of::<Slot>()
            + self.free.capacity() * 4
            + self
                .boxes
                .iter()
                .map(|b| b.children.capacity() * size_of::<BoxId>())
                .sum::<usize>()
    }

    /// Number of boxes.
    pub fn len(&self) -> usize {
        self.live
    }

    /// Whether the tree has no boxes.
    pub fn is_empty(&self) -> bool {
        self.live == 0
    }

    /// Number of slots of the arena (boxes and released slots).
    pub(crate) fn slot_count(&self) -> usize {
        self.slots.len()
    }

    /// Starts a pass: the boxes in the arena become the kept ones.
    pub(crate) fn begin_pass(&mut self) {
        self.pass += 1;
        self.fresh = 0;
        self.built = 0;
        self.created.clear();
        self.released.clear();
        self.recorded.clear();
        self.spliced.clear();
        self.memo_hits = 0;
    }

    /// Whether box `id` was kept from an earlier pass: it and its whole
    /// subtree are what they were then.
    pub(crate) fn is_kept(&self, id: BoxId) -> bool {
        self.slots
            .get(id.index())
            .is_some_and(|s| s.live && s.born < self.pass)
    }

    /// The current pass.
    pub(crate) fn pass(&self) -> u32 {
        self.pass
    }

    /// The pass that made box `id`.
    pub(crate) fn born(&self, id: BoxId) -> u32 {
        self.slots[id.index()].born
    }

    /// The slots of the boxes of earlier passes that the current pass
    /// released.
    pub(crate) fn released(&self) -> &[u32] {
        &self.released
    }

    /// Number of boxes kept from earlier passes.
    pub(crate) fn kept(&self) -> usize {
        self.live - self.fresh
    }

    /// Number of boxes created in the current pass (released ones included).
    pub(crate) fn built(&self) -> usize {
        self.built
    }

    /// Whether the subtree of `id` holds a fieldset's rendered legend.
    pub(crate) fn has_legend(&self, id: BoxId) -> bool {
        self.slots.get(id.index()).is_some_and(|s| s.legend)
    }

    /// Whether the subtree of `id` has a box with a vertical writing mode
    /// (kept up to date as boxes are added, like [`BoxTree::has_legend`]:
    /// a horizontal document finds out without walking its tree).
    pub(crate) fn has_vertical(&self, id: BoxId) -> bool {
        self.slots.get(id.index()).is_some_and(|s| s.vertical)
    }

    pub(crate) fn push(&mut self, b: LayoutBox) -> BoxId {
        let legend = b.rendered_legend.is_some() || b.children.iter().any(|&c| self.has_legend(c));
        let vertical =
            b.style.writing_mode.is_vertical() || b.children.iter().any(|&c| self.has_vertical(c));
        let slot = Slot {
            live: true,
            born: self.pass,
            legend,
            vertical,
            seen: 0,
            spliced: 0,
            forward: NO_BOX,
        };
        self.live += 1;
        self.fresh += 1;
        self.built += 1;
        let id = match self.free.pop() {
            Some(i) => {
                self.boxes[i as usize] = b;
                self.slots[i as usize] = slot;
                BoxId(i)
            }
            None => {
                let id = BoxId(u32::try_from(self.boxes.len()).unwrap_or(u32::MAX));
                self.boxes.push(b);
                self.slots.push(slot);
                id
            }
        };
        if self.pass > 0 {
            self.created.push(id.0);
        }
        id
    }

    /// Releases the boxes of the current pass that are not in the tree:
    /// the builder makes boxes it then leaves out (white space between
    /// table parts, markers nobody takes, ...).
    pub(crate) fn release_orphans(&mut self) {
        let pass = self.pass;
        let mut stack: Vec<BoxId> = self.root.into_iter().collect();
        if let Some(r) = self.root {
            self.slots[r.index()].seen = pass;
        }
        // Boxes kept from earlier passes have no new boxes below them.
        while let Some(id) = stack.pop() {
            if self.slots[id.index()].born != pass {
                continue;
            }
            for &c in &self.boxes[id.index()].children {
                self.slots[c.index()].seen = pass;
                stack.push(c);
            }
        }
        for i in std::mem::take(&mut self.created) {
            let s = self.slots[i as usize];
            if s.live && s.born == pass && s.seen != pass {
                self.release(BoxId(i));
            }
        }
        // Kept boxes taken from a memo that the parent then left out, or
        // whose new parent was left out: nothing else holds them now.
        for id in std::mem::take(&mut self.spliced) {
            let s = self.slots[id.index()];
            if s.live && s.seen != pass {
                let mut stack = vec![id];
                while let Some(id) = stack.pop() {
                    stack.append(&mut self.boxes[id.index()].children);
                    self.release(id);
                }
            }
        }
    }

    /// Appends `children` to box `id` (a box of the current pass).
    fn extend_children(&mut self, id: BoxId, children: Vec<BoxId>) {
        let legend = children.iter().any(|&c| self.has_legend(c));
        let vertical = children.iter().any(|&c| self.has_vertical(c));
        self.slots[id.index()].legend |= legend;
        self.slots[id.index()].vertical |= vertical;
        self.boxes[id.index()].children.extend(children);
    }

    /// Releases box `id` (not its children): its slot is free for a later
    /// box.
    pub(crate) fn release(&mut self, id: BoxId) {
        let i = id.index();
        let Some(slot) = self.slots.get_mut(i).filter(|s| s.live) else {
            debug_assert!(false, "box {id:?} released twice");
            return;
        };
        slot.live = false;
        slot.forward = NO_BOX;
        let born = slot.born;
        if born == self.pass {
            self.fresh -= 1;
        } else {
            self.released.push(i as u32);
            if let Some(node) = self.boxes[i].node
                && self.memo.get(&node).is_some_and(|m| m.holds(id, born))
            {
                // A box of an element that was not built again: its memo
                // would only be found unusable later.
                self.memo.remove(&node);
            }
        }
        self.live -= 1;
        let tombstone = self
            .tombstone
            .get_or_insert_with(|| Arc::new(ComputedValues::initial()))
            .clone();
        let b = &mut self.boxes[i];
        b.kind = BoxKind::LineBreak;
        b.node = None;
        b.pseudo = None;
        b.style = tombstone;
        b.children = Vec::new();
        b.rendered_legend = None;
        self.free.push(i as u32);
    }

    /// Checks the arena (tests and verification): every box is reachable
    /// from the root exactly once, and the free list holds the other slots.
    pub(crate) fn check_consistency(&self) -> Result<(), String> {
        let mut seen = vec![false; self.boxes.len()];
        let mut reached = 0usize;
        let mut stack: Vec<BoxId> = self.root.into_iter().collect();
        while let Some(id) = stack.pop() {
            let i = id.index();
            match self.slots.get(i) {
                Some(s) if s.live => {}
                _ => return Err(format!("box {i} is reachable but released")),
            }
            if std::mem::replace(&mut seen[i], true) {
                return Err(format!("box {i} is reachable twice"));
            }
            reached += 1;
            let legend = self.boxes[i].rendered_legend.is_some()
                || self.boxes[i].children.iter().any(|&c| self.has_legend(c));
            if legend != self.slots[i].legend {
                return Err(format!("box {i} has a stale legend flag"));
            }
            let vertical = self.boxes[i].style.writing_mode.is_vertical()
                || self.boxes[i].children.iter().any(|&c| self.has_vertical(c));
            if vertical != self.slots[i].vertical {
                return Err(format!("box {i} has a stale writing-mode flag"));
            }
            stack.extend(self.boxes[i].children.iter().copied());
        }
        if reached != self.live {
            return Err(format!(
                "{reached} boxes are reachable, {} are live",
                self.live
            ));
        }
        let live = self.slots.iter().filter(|s| s.live).count();
        if live != self.live || self.free.len() + live != self.slots.len() {
            return Err(format!(
                "{live} live slots and {} free ones of {}, {} counted",
                self.free.len(),
                self.slots.len(),
                self.live
            ));
        }
        if self.free.iter().any(|&i| self.slots[i as usize].live) {
            return Err("a live slot is in the free list".into());
        }
        let fresh = self
            .slots
            .iter()
            .filter(|s| s.live && s.born == self.pass)
            .count();
        if fresh != self.fresh {
            return Err(format!("{fresh} new boxes, {} counted", self.fresh));
        }
        Ok(())
    }

    /// A readable dump of the box tree (one box per line, indented).
    pub fn dump(&self, dom: &Dom) -> String {
        let mut out = String::new();
        let Some(root) = self.root else {
            return out;
        };
        let mut stack = vec![(root, 0usize)];
        while let Some((id, depth)) = stack.pop() {
            let b = self.get(id);
            for _ in 0..depth {
                out.push_str("  ");
            }
            let kind = match &b.kind {
                BoxKind::BlockFlow => "BlockFlow".to_owned(),
                BoxKind::InlineFlow => "InlineFlow".to_owned(),
                BoxKind::Inline => "Inline".to_owned(),
                BoxKind::Text(t) => format!("Text {:?}", t),
                BoxKind::LineBreak => "LineBreak".to_owned(),
                BoxKind::Replaced(r) => format!("Replaced {:?}", r.kind),
                BoxKind::Flex => "Flex".to_owned(),
                BoxKind::Grid => "Grid".to_owned(),
                BoxKind::Table => "Table".to_owned(),
                BoxKind::TableRowGroup => "TableRowGroup".to_owned(),
                BoxKind::TableRow => "TableRow".to_owned(),
                BoxKind::TableColumnGroup => "TableColumnGroup".to_owned(),
                BoxKind::TableColumn => "TableColumn".to_owned(),
            };
            let kind = if matches!(
                b.style.display,
                Display::Internal(DisplayInternal::TableCell)
            ) && b.is_block_container()
            {
                format!("{kind} cell")
            } else if matches!(
                b.style.display,
                Display::Internal(DisplayInternal::TableCaption)
            ) && b.is_block_container()
            {
                format!("{kind} caption")
            } else {
                kind
            };
            out.push_str(&kind);
            out.push(' ');
            out.push_str(&describe_node(dom, b.node, b.pseudo));
            if b.is_float() {
                out.push_str(" float");
            }
            if b.is_absolutely_positioned() {
                out.push_str(" abspos");
            }
            if b.is_atomic_inline() {
                out.push_str(" atomic");
            }
            out.push('\n');
            for &c in b.children.iter().rev() {
                stack.push((c, depth + 1));
            }
        }
        out
    }
}

/// `<tag#id>` / `::before` / `anon` description of a node for dumps.
pub(crate) fn describe_node(
    dom: &Dom,
    node: Option<NodeId>,
    pseudo: Option<PseudoElement>,
) -> String {
    let mut s = match node {
        None => "(anon)".to_owned(),
        Some(n) if dom.contains(n) => match dom.data(n) {
            NodeData::Element(e) => match e.attribute("id") {
                Some(id) => format!("<{}#{}>", e.local_name, id),
                None => format!("<{}>", e.local_name),
            },
            NodeData::Text(_) => "#text".to_owned(),
            _ => "#node".to_owned(),
        },
        Some(_) => "(stale)".to_owned(),
    };
    match pseudo {
        Some(PseudoElement::Before) => s.push_str("::before"),
        Some(PseudoElement::After) => s.push_str("::after"),
        Some(PseudoElement::Marker) => s.push_str("::marker"),
        Some(PseudoElement::Backdrop) => s.push_str("::backdrop"),
        None => {}
    }
    s
}

#[derive(Debug, Clone, Copy)]
enum Item {
    Inline(BoxId),
    Block(BoxId),
    OutOfFlow(BoxId),
    /// An internal table box (row group, row, cell, caption, column
    /// group, column) still looking for its table parent.
    TablePart(BoxId),
}

/// The items an element generates: usually one box, kept without a
/// vector.
#[derive(Debug, Clone)]
enum Items {
    None,
    One(Item),
    Many(Vec<Item>),
}

impl From<Vec<Item>> for Items {
    fn from(v: Vec<Item>) -> Items {
        Items::Many(v)
    }
}

impl Items {
    fn as_slice(&self) -> &[Item] {
        match self {
            Items::None => &[],
            Items::One(i) => std::slice::from_ref(i),
            Items::Many(v) => v,
        }
    }

    fn into_vec(self) -> Vec<Item> {
        match self {
            Items::None => Vec::new(),
            Items::One(i) => vec![i],
            Items::Many(v) => v,
        }
    }
}

impl IntoIterator for Items {
    type Item = Item;
    type IntoIter = std::iter::Chain<std::option::IntoIter<Item>, std::vec::IntoIter<Item>>;

    fn into_iter(self) -> Self::IntoIter {
        let (one, many) = match self {
            Items::None => (None, Vec::new()),
            Items::One(i) => (Some(i), Vec::new()),
            Items::Many(v) => (None, v),
        };
        one.into_iter().chain(many)
    }
}

impl Item {
    fn id(self) -> BoxId {
        match self {
            Item::Inline(id) | Item::Block(id) | Item::OutOfFlow(id) | Item::TablePart(id) => id,
        }
    }

    /// The same kind of item for box `id`.
    fn with_id(self, id: BoxId) -> Item {
        match self {
            Item::Inline(_) => Item::Inline(id),
            Item::Block(_) => Item::Block(id),
            Item::OutOfFlow(_) => Item::OutOfFlow(id),
            Item::TablePart(_) => Item::TablePart(id),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Level {
    Inline,
    Atomic,
    Block,
}

fn level_of(style: &ComputedValues) -> Level {
    if is_out_of_flow(style) {
        return Level::Block;
    }
    match style.display {
        Display::Normal {
            outside: DisplayOutside::Inline,
            inside: DisplayInside::Flow | DisplayInside::Ruby,
            ..
        } => Level::Inline,
        Display::Normal {
            outside: DisplayOutside::Inline,
            ..
        } => Level::Atomic,
        _ => Level::Block,
    }
}

/// The decoration a box with values `style` draws on its text.
fn own_decoration(style: &ComputedValues) -> Option<TextDecoration> {
    let line = style.text_decoration_line;
    (line.underline || line.overline || line.line_through).then_some(TextDecoration {
        line,
        style: style.text_decoration_style,
        color: style.text_decoration_color,
    })
}

/// The decorations the box tree gives the text of element `owner` (of its
/// `pseudo`-element), with the values `style` gives for the elements; or
/// `None` when an element on the way up has none.
pub(crate) fn text_decorations(
    dom: &Dom,
    owner: NodeId,
    pseudo: Option<PseudoElement>,
    style: &dyn Fn(NodeId, Option<PseudoElement>) -> Option<Arc<ComputedValues>>,
) -> Option<Vec<TextDecoration>> {
    // Those of its ancestors do not propagate into atomic inlines or
    // out-of-flow boxes.
    let ends_at = |s: &ComputedValues| is_out_of_flow(s) || level_of(s) == Level::Atomic;
    // (Innermost first.)
    let mut out = Vec::new();
    if pseudo == Some(PseudoElement::Marker) {
        return Some(out);
    }
    let mut ended = false;
    if pseudo.is_some() {
        let s = style(owner, pseudo)?;
        out.extend(own_decoration(&s));
        ended = ends_at(&s);
    }
    let mut at = Some(owner);
    while let Some(n) = at.filter(|&n| !ended && dom.element(n).is_some()) {
        let s = style(n, None)?;
        if s.display != Display::Contents {
            out.extend(own_decoration(&s));
            ended = ends_at(&s);
        }
        at = dom.flat_tree_parent(n);
    }
    out.reverse();
    Some(out)
}

/// `style` with `overflow: visible` (kept out of line: the copy is large and
/// [`Builder::element_items`] is on the recursion path).
#[inline(never)]
fn visible_overflow(style: &ComputedValues) -> Arc<ComputedValues> {
    let mut s = style.clone();
    s.overflow_x = rustomium_style::computed::Overflow::Visible;
    s.overflow_y = rustomium_style::computed::Overflow::Visible;
    Arc::new(s)
}

/// Style of an anonymous box: inherits from `parent`, with `display`.
fn anon_style(parent: &ComputedValues, display: Display) -> Arc<ComputedValues> {
    let mut s = ComputedValues::inherited_from(parent);
    s.display = display;
    Arc::new(s)
}

/// Per-parent `list-item` counter state (HTML `ol start/reversed`, `li value`).
#[derive(Debug, Default)]
struct ListCounter {
    next: Option<i64>,
    step: i64,
}

impl ListCounter {
    /// Counts a list item (with the HTML `value` attribute `value`) and
    /// returns its ordinal: `value` resets, otherwise the count goes on.
    fn advance(&mut self, value: Option<i64>) -> i64 {
        let ordinal = match value {
            Some(v) => v,
            None => self.next.unwrap_or(1),
        };
        let step = if self.step == 0 { 1 } else { self.step };
        self.next = Some(ordinal.saturating_add(step));
        if self.step == 0 {
            self.step = 1;
        }
        ordinal
    }
}

/// How a list item's `element_items` call used its parent's counter.
#[derive(Debug, Clone, Copy)]
struct ListStep {
    /// The `value` attribute.
    value: Option<i64>,
    /// The marker shows the ordinal counted on from the preceding items
    /// (or, in a document with counters, any ordinal).
    numbered: bool,
}

struct Builder<'a> {
    dom: &'a Dom,
    styles: &'a dyn StyleLookup,
    intrinsic: Option<&'a dyn IntrinsicSizes>,
    tree: &'a mut BoxTree,
    /// No text decorations (shared, not allocated per box).
    no_decor: Arc<[TextDecoration]>,
    /// A partial build: the elements to build (see the `partial` module).
    dirty: Option<&'a Dirty>,
    /// Memos are recorded.
    memos: bool,
    root_element: Option<NodeId>,
    /// Number of shadow hosts being built below which no memo is used.
    forced: u32,
    /// The element being built read elements that have no memo.
    volatile: bool,
    /// The element being built is a list item: how it counted.
    list_step: Option<ListStep>,
    /// The document's counters, when it uses any.
    counters: Option<Arc<counters::CounterValues>>,
}

/// The root element of `document` (which may be an element itself).
fn root_element_of(dom: &Dom, document: NodeId) -> Option<NodeId> {
    if !dom.contains(document) {
        return None;
    }
    match dom.data(document) {
        NodeData::Element(_) => Some(document),
        _ => dom.document_element(document),
    }
}

/// The sizing inputs of the replaced box of element `node`, if it is a
/// replaced element (`<br>` aside): what the element's attributes and the
/// [`IntrinsicSizes`] hook say now.
fn replaced_of(
    dom: &Dom,
    intrinsic: Option<&dyn IntrinsicSizes>,
    node: NodeId,
) -> Option<Replaced> {
    let el = dom.element(node)?;
    let html = el.namespace == Some(Namespace::Html);
    let local = &*el.local_name;
    let widget = if html {
        intrinsic.and_then(|p| p.widget(node))
    } else {
        None
    };
    let kind = if widget.is_some() {
        ReplacedKind::Widget
    } else if html {
        match local {
            "img" => ReplacedKind::Image,
            "canvas" => ReplacedKind::Canvas,
            "video" => ReplacedKind::Video,
            "iframe" | "embed" => ReplacedKind::Embedded,
            "object" if intrinsic.is_some_and(|p| p.embeds_document(node)) => {
                ReplacedKind::Embedded
            }
            _ => return None,
        }
    } else if el.namespace == Some(Namespace::Svg) && local == "svg" {
        ReplacedKind::Svg
    } else {
        return None;
    };
    let natural = match widget {
        Some(w) => Some(NaturalDimensions::from_size(w.size)),
        None => intrinsic
            .and_then(|p| p.natural_dimensions(node))
            .or_else(|| (kind == ReplacedKind::Svg).then(|| svg_natural(el)))
            .or_else(|| (kind == ReplacedKind::Canvas).then(|| canvas_natural(el))),
    };
    // An `<svg>` root's `width`/`height` attributes are presentation
    // attributes (CSS `width`/`height`), not HTML dimensions; a
    // `<canvas>`'s give its bitmap (natural) size.
    let html_dims = widget.is_none() && kind != ReplacedKind::Svg && kind != ReplacedKind::Canvas;
    let (intrinsic, natural_ratio) = match natural {
        Some(NaturalDimensions {
            width: Some(w),
            height: Some(h),
            ..
        }) => (Some(Size::new(w, h)), None),
        Some(NaturalDimensions {
            width: Some(w),
            height: None,
            ratio: Some(r),
        }) if r > 0.0 => (Some(Size::new(w, w / r)), None),
        Some(NaturalDimensions {
            width: None,
            height: Some(h),
            ratio: Some(r),
        }) => (Some(Size::new(h * r, h)), None),
        Some(NaturalDimensions {
            width: None,
            height: None,
            ratio: Some(r),
        }) if r.is_finite() && r > 0.0 => (None, Some(r)),
        _ => (None, None),
    };
    Some(Replaced {
        kind,
        intrinsic,
        natural_ratio,
        attr_width: el
            .attribute("width")
            .and_then(parse_dimension)
            .filter(|_| html_dims),
        attr_height: el
            .attribute("height")
            .and_then(parse_dimension)
            .filter(|_| html_dims),
        baseline: widget.and_then(|w| w.baseline),
        ignores_aspect_ratio: html && local == "audio",
    })
}

fn content_text(content: &Content) -> Option<String> {
    match content {
        Content::Normal | Content::None => None,
        Content::Items(items) => {
            let mut s = String::new();
            for item in items.iter() {
                match item {
                    ContentItem::String(t) | ContentItem::Attr(t) => s.push_str(t),
                    ContentItem::OpenQuote => s.push('\u{201C}'),
                    ContentItem::CloseQuote => s.push('\u{201D}'),
                    // (Resolved by the `counters` module when used.)
                    ContentItem::Counter(..) | ContentItem::Counters(..) => {}
                }
            }
            Some(s)
        }
    }
}

/// HTML "rules for parsing non-negative integers" (leading digits).
fn parse_html_uint(v: &str) -> Option<u32> {
    let v = v.trim_start_matches(|c: char| c.is_ascii_whitespace());
    let v = v.strip_prefix('+').unwrap_or(v);
    let end = v.find(|c: char| !c.is_ascii_digit()).unwrap_or(v.len());
    if end == 0 {
        return None;
    }
    Some(
        v[..end]
            .parse::<u64>()
            .map_or(u32::MAX, |n| n.min(u64::from(u32::MAX)) as u32),
    )
}

/// The natural size of a `<canvas>` without a bitmap: its `width` and
/// `height` attributes (rules for parsing non-negative integers), 300×150
/// by default (HTML §4.12.5).
fn canvas_natural(el: &rustomium_dom::ElementData) -> NaturalDimensions {
    let dim = |name: &str, default: f32| {
        el.attribute(name)
            .and_then(|v| {
                let t = v.trim_start_matches(|c: char| c.is_ascii_whitespace());
                let t = t.strip_prefix('+').unwrap_or(t);
                let end = t.find(|c: char| !c.is_ascii_digit()).unwrap_or(t.len());
                t[..end].parse::<u32>().ok().filter(|&n| n <= 0x7fff_ffff)
            })
            .map_or(default, |n| n as f32)
    };
    NaturalDimensions::from_size(Size::new(dim("width", 300.0), dim("height", 150.0)))
}

/// The natural dimensions of an inline `<svg>` root (SVG 2 §8.2): its
/// `width`/`height` attributes when they are absolute lengths, and the
/// ratio of both, else of the `viewBox`.
fn svg_natural(el: &rustomium_dom::ElementData) -> NaturalDimensions {
    let length = |name: &str| -> Option<f32> {
        let v = el.attribute(name)?.trim();
        let split = v
            .find(|c: char| !(c.is_ascii_digit() || matches!(c, '.' | '-' | '+' | 'e' | 'E')))
            .unwrap_or(v.len());
        let n: f32 = v[..split].parse().ok()?;
        let factor = match v[split..].trim() {
            "" | "px" => 1.0,
            "in" => 96.0,
            "cm" => 96.0 / 2.54,
            "mm" => 96.0 / 25.4,
            "pt" => 4.0 / 3.0,
            "pc" => 16.0,
            _ => return None,
        };
        let px = n * factor;
        (px.is_finite() && px >= 0.0).then_some(px)
    };
    let width = length("width");
    let height = length("height");
    let view_box = el.attribute("viewBox").and_then(|vb| {
        let n = vb
            .split(|c: char| c == ',' || c.is_ascii_whitespace())
            .filter(|t| !t.is_empty())
            .map(|t| t.parse::<f32>().ok())
            .collect::<Option<Vec<_>>>()?;
        (n.len() == 4 && n[2] > 0.0 && n[3] > 0.0 && n[2].is_finite() && n[3].is_finite())
            .then(|| n[2] / n[3])
    });
    let ratio = match (width, height) {
        (Some(w), Some(h)) if w > 0.0 && h > 0.0 => Some(w / h),
        (Some(_), Some(_)) => None,
        _ => view_box,
    };
    NaturalDimensions {
        width,
        height,
        ratio,
    }
}

fn parse_dimension(v: &str) -> Option<f32> {
    // HTML "rules for parsing dimension values", simplified: leading digits
    // with an optional fraction.
    let v = v.trim_start();
    let end = v
        .char_indices()
        .find(|(_, c)| !(c.is_ascii_digit() || *c == '.'))
        .map_or(v.len(), |(i, _)| i);
    let n: f32 = v[..end].parse().ok()?;
    (n.is_finite() && n >= 0.0).then_some(n)
}

/// Marker text for an ordinal, per CSS Counter Styles 3 predefined styles:
/// the counter representation and its suffix (`". "` for numeric
/// styles, a space for symbols).
///
/// <https://drafts.csswg.org/css-counter-styles-3/#predefined-counters>
pub(crate) fn marker_string(kind: &ListStyleType, ordinal: i64) -> Option<String> {
    let text = counter_text(kind, ordinal);
    Some(match kind {
        ListStyleType::None => return None,
        ListStyleType::Disc | ListStyleType::Circle | ListStyleType::Square => text + " ",
        ListStyleType::String(_) => text,
        // (`symbols()` styles have a space as their suffix.)
        ListStyleType::Symbols(_) => text + " ",
        _ => text + ". ",
    })
}

/// The representation of counter value `ordinal` in counter style `kind`
/// (without a suffix; empty for `none`), as `counter()` gives it.
pub(crate) fn counter_text(kind: &ListStyleType, ordinal: i64) -> String {
    let alpha = |n: i64, upper: bool| -> String {
        if n <= 0 {
            return n.to_string();
        }
        let mut n = n;
        let mut out = Vec::new();
        while n > 0 {
            n -= 1;
            let c = (b'a' + (n % 26) as u8) as char;
            out.push(if upper { c.to_ascii_uppercase() } else { c });
            n /= 26;
        }
        out.iter().rev().collect()
    };
    let roman = |n: i64, upper: bool| -> String {
        if !(1..4000).contains(&n) {
            return n.to_string();
        }
        const TABLE: [(i64, &str); 13] = [
            (1000, "m"),
            (900, "cm"),
            (500, "d"),
            (400, "cd"),
            (100, "c"),
            (90, "xc"),
            (50, "l"),
            (40, "xl"),
            (10, "x"),
            (9, "ix"),
            (5, "v"),
            (4, "iv"),
            (1, "i"),
        ];
        let mut n = n;
        let mut s = String::new();
        for (v, r) in TABLE {
            while n >= v {
                s.push_str(r);
                n -= v;
            }
        }
        if upper { s.to_uppercase() } else { s }
    };
    let greek = |n: i64| -> String {
        const LETTERS: [char; 24] = [
            'α', 'β', 'γ', 'δ', 'ε', 'ζ', 'η', 'θ', 'ι', 'κ', 'λ', 'μ', 'ν', 'ξ', 'ο', 'π', 'ρ',
            'σ', 'τ', 'υ', 'φ', 'χ', 'ψ', 'ω',
        ];
        if n <= 0 {
            return n.to_string();
        }
        let mut n = n;
        let mut out = Vec::new();
        while n > 0 {
            n -= 1;
            out.push(LETTERS[(n % 24) as usize]);
            n /= 24;
        }
        out.iter().rev().collect()
    };
    match kind {
        ListStyleType::None => String::new(),
        ListStyleType::Disc => "\u{2022}".to_owned(),
        ListStyleType::Circle => "\u{25E6}".to_owned(),
        ListStyleType::Square => "\u{25AA}".to_owned(),
        ListStyleType::Decimal => ordinal.to_string(),
        ListStyleType::DecimalLeadingZero => {
            if (0..10).contains(&ordinal) {
                format!("0{ordinal}")
            } else if (-9..0).contains(&ordinal) {
                format!("-0{}", -ordinal)
            } else {
                ordinal.to_string()
            }
        }
        ListStyleType::LowerAlpha => alpha(ordinal, false),
        ListStyleType::UpperAlpha => alpha(ordinal, true),
        ListStyleType::LowerRoman => roman(ordinal, false),
        ListStyleType::UpperRoman => roman(ordinal, true),
        ListStyleType::LowerGreek => greek(ordinal),
        ListStyleType::String(s) => s.to_string(),
        ListStyleType::Symbols(s) => symbols_text(s, ordinal),
    }
}

/// The representation of `ordinal` in a `symbols()` counter style (CSS
/// Counter Styles 3 §3.1): `decimal` outside the system's range.
fn symbols_text(s: &rustomium_style::computed::CounterSymbols, ordinal: i64) -> String {
    use rustomium_style::computed::SymbolsType;
    let sym = &s.symbols;
    let n = sym.len() as i64;
    match s.kind {
        SymbolsType::Cyclic => sym[(ordinal - 1).rem_euclid(n) as usize].to_string(),
        SymbolsType::Fixed => match usize::try_from(ordinal - 1) {
            Ok(i) if i < sym.len() => sym[i].to_string(),
            _ => ordinal.to_string(),
        },
        SymbolsType::Symbolic if ordinal >= 1 => {
            let i = ((ordinal - 1) % n) as usize;
            let reps = ((ordinal - 1) / n + 1).min(1000) as usize;
            sym[i].repeat(reps)
        }
        SymbolsType::Alphabetic if ordinal >= 1 => {
            let mut v = ordinal;
            let mut out = Vec::new();
            while v > 0 {
                v -= 1;
                out.push(&*sym[(v % n) as usize]);
                v /= n;
            }
            out.iter().rev().copied().collect()
        }
        SymbolsType::Numeric => {
            // (Negative values take a `-` sign, as `symbols()` styles do.)
            let mut v = ordinal.unsigned_abs();
            let n = n as u64;
            let mut out = Vec::new();
            loop {
                out.push(&*sym[(v % n) as usize]);
                v /= n;
                if v == 0 {
                    break;
                }
            }
            let digits: String = out.iter().rev().copied().collect();
            if ordinal < 0 {
                format!("-{digits}")
            } else {
                digits
            }
        }
        SymbolsType::Symbolic | SymbolsType::Alphabetic => ordinal.to_string(),
    }
}

impl Builder<'_> {
    /// Appends the boxes of the top layer (each element's `::backdrop`,
    /// then the element) to the root box, so they are positioned against
    /// the initial containing block and paint above everything else.
    fn top_layer_boxes(
        &mut self,
        root: NodeId,
        root_box: BoxId,
        markers: &mut Vec<BoxId>,
        counter: &mut ListCounter,
    ) {
        if self.dom.top_layer().is_empty() || self.tree.get(root_box).kind != BoxKind::BlockFlow {
            return;
        }
        let doc = self.dom.node_document(root);
        let top: Vec<NodeId> = self
            .dom
            .top_layer()
            .iter()
            .copied()
            .filter(|&e| {
                self.dom.contains(e)
                    && self.dom.node_document(e) == doc
                    && self.dom.is_connected(e)
                    && self.dom.is_inclusive_ancestor(root, e)
            })
            .collect();
        let empty: Arc<[TextDecoration]> = Arc::from([]);
        for el in top {
            let backdrop = self
                .styles
                .element_styles(el)
                .and_then(|s| s.backdrop.clone());
            let mut ids = Vec::new();
            if let Some(bs) = backdrop {
                ids.push(self.new_box(
                    BoxKind::BlockFlow,
                    Some(el),
                    Some(PseudoElement::Backdrop),
                    bs,
                    Vec::new(),
                    empty.clone(),
                ));
            }
            for item in self.element_items(el, 1, &empty, markers, counter) {
                match item {
                    Item::Block(id) | Item::OutOfFlow(id) => ids.push(id),
                    Item::Inline(_) | Item::TablePart(_) => {}
                }
            }
            self.tree.extend_children(root_box, ids);
        }
    }

    fn new_box(
        &mut self,
        kind: BoxKind,
        node: Option<NodeId>,
        pseudo: Option<PseudoElement>,
        style: Arc<ComputedValues>,
        children: Vec<BoxId>,
        decorations: Arc<[TextDecoration]>,
    ) -> BoxId {
        let rendered_legend = match (&kind, node, pseudo) {
            (BoxKind::BlockFlow | BoxKind::InlineFlow, Some(n), None) => self.rendered_legend(n),
            _ => None,
        };
        let is_button =
            pseudo.is_none() && node.is_some_and(|n| self.dom.is_html_element(n, "button"));
        // A fieldset's contents are an independent formatting context
        // (HTML §15.3.13): a line clamp on the fieldset clamps nothing.
        let style = match node {
            Some(n) if style.clamp_lines > 0 && self.dom.is_html_element(n, "fieldset") => {
                let mut s = (*style).clone();
                s.clamp_lines = 0;
                Arc::new(s)
            }
            _ => style,
        };
        self.tree.push(LayoutBox {
            kind,
            node,
            pseudo,
            style,
            children,
            decorations,
            first_part: true,
            last_part: true,
            span: 1,
            row_span: 1,
            rendered_legend,
            is_button,
        })
    }

    /// The rendered legend of an HTML `fieldset`: its first `legend` child,
    /// if that is in flow.
    fn rendered_legend(&self, node: NodeId) -> Option<NodeId> {
        if !self.dom.is_html_element(node, "fieldset") {
            return None;
        }
        let legend = self
            .dom
            .element_children(node)
            .find(|&c| self.dom.is_html_element(c, "legend"))?;
        let style = &self.styles.element_styles(legend)?.primary;
        (style.display != Display::None && !is_out_of_flow(style)).then_some(legend)
    }

    fn text_box(
        &mut self,
        node: Option<NodeId>,
        pseudo: Option<PseudoElement>,
        text: &str,
        style: &Arc<ComputedValues>,
        decor: &Arc<[TextDecoration]>,
    ) -> BoxId {
        self.new_box(
            BoxKind::Text(Arc::from(text)),
            node,
            pseudo,
            style.clone(),
            Vec::new(),
            decor.clone(),
        )
    }

    fn with_own_decorations(
        decor: &Arc<[TextDecoration]>,
        style: &ComputedValues,
    ) -> Arc<[TextDecoration]> {
        let Some(own) = own_decoration(style) else {
            return decor.clone();
        };
        let mut v: Vec<TextDecoration> = decor.iter().copied().collect();
        v.push(own);
        Arc::from(v)
    }

    /// Whether `item` is inline content that is not just collapsible white space.
    fn is_significant(&self, item: &Item) -> bool {
        match item {
            Item::Inline(id) => {
                let b = self.tree.get(*id);
                match &b.kind {
                    BoxKind::Text(t) => {
                        let collapsible =
                            matches!(b.style.white_space_collapse, WhiteSpaceCollapse::Collapse);
                        !(collapsible
                            && t.chars()
                                .all(|c| matches!(c, ' ' | '\t' | '\n' | '\r' | '\u{c}')))
                    }
                    _ => true,
                }
            }
            Item::Block(_) | Item::TablePart(_) => true,
            Item::OutOfFlow(_) => false,
        }
    }

    /// Whether `item` is a text box of white space only (whatever its
    /// `white-space`).
    fn is_white_space_text(&self, item: &Item) -> bool {
        let Item::Inline(id) = item else { return false };
        matches!(&self.tree.get(*id).kind, BoxKind::Text(t)
            if t.chars().all(|c| matches!(c, ' ' | '\t' | '\n' | '\r' | '\u{c}')))
    }

    /// The children of a table, row group or row without the white space
    /// text between (or before or after) internal table boxes: CSS 2
    /// §17.2.1 rule 1.3, preserved white space too.
    fn drop_table_white_space(&self, items: Vec<Item>) -> Vec<Item> {
        if !items.iter().any(|i| self.is_white_space_text(i)) {
            return items;
        }
        let part = |i: Option<&Item>| i.is_none_or(|i| matches!(i, Item::TablePart(_)));
        let keep: Vec<bool> = (0..items.len())
            .map(|i| {
                !self.is_white_space_text(&items[i])
                    || !(part(i.checked_sub(1).and_then(|p| items.get(p)))
                        && part(items.get(i + 1)))
            })
            .collect();
        items
            .into_iter()
            .zip(keep)
            .filter_map(|(item, k)| k.then_some(item))
            .collect()
    }

    /// Boxes generated by `node` (an element) and its subtree. In a tree
    /// that is updated in passes, the call leaves a memo, and a partial
    /// build takes the items of elements that are not dirty from theirs
    /// (see the `partial` module).
    fn element_items(
        &mut self,
        node: NodeId,
        depth: usize,
        parent_decor: &Arc<[TextDecoration]>,
        markers: &mut Vec<BoxId>,
        counter: &mut ListCounter,
    ) -> Items {
        if !self.memos {
            return self.build_element(node, depth, parent_decor, markers, counter);
        }
        let offered = !markers.is_empty();
        let counter_in = (counter.next, counter.step);
        if let Some(dirty) = self.dirty
            && self.forced == 0
            && !offered
            && !dirty.contains(node)
            && !(dirty.root_changed() && self.dom.parent(node) == self.root_element)
            && let Some(memo) = self.tree.memo(node)
            && memo.reusable(
                depth,
                parent_decor,
                counter_in,
                self.styles.element_styles(node),
                &self.tree.slots,
            )
        {
            if let Some(step) = memo.list_step() {
                counter.advance(step.value);
            }
            let items = memo.items();
            for item in items.as_slice() {
                self.tree.splice(item.id());
            }
            self.tree.memo_hits += 1;
            return items;
        }
        let host = self.dirty.is_some_and(|d| d.is_forced_host(node));
        self.forced += u32::from(host);
        let outer = (std::mem::take(&mut self.volatile), self.list_step.take());
        let items = self.build_element(node, depth, parent_decor, markers, counter);
        let (volatile, list_step) = (self.volatile, self.list_step);
        (self.volatile, self.list_step) = outer;
        self.forced -= u32::from(host);
        let memo = Memo::new(
            self.styles.element_styles(node),
            depth,
            parent_decor,
            offered,
            counter_in,
            list_step,
            &items,
            volatile,
            &self.tree.slots,
        );
        self.tree.record(node, memo);
        items
    }

    /// Builds the boxes of `node` (an element) and its subtree.
    fn build_element(
        &mut self,
        node: NodeId,
        depth: usize,
        parent_decor: &Arc<[TextDecoration]>,
        markers: &mut Vec<BoxId>,
        counter: &mut ListCounter,
    ) -> Items {
        let Some(es) = self.styles.element_styles(node) else {
            return Items::None;
        };
        let es = es.clone();
        let mut style = es.primary.clone();
        // `overflow` on <body> propagates to the viewport when the root's is
        // `visible` (CSS Overflow 3 §3.3): the body itself then uses `visible`.
        if style.overflow_x != rustomium_style::computed::Overflow::Visible
            && self.dom.is_html_element(node, "body")
            && let Some(parent) = self.dom.parent(node)
            && self.dom.is_html_element(parent, "html")
            && self
                .dom
                .parent(parent)
                .is_some_and(|d| !matches!(self.dom.data(d), NodeData::Element(_)))
            && self.styles.element_styles(parent).is_some_and(|p| {
                p.primary.overflow_x == rustomium_style::computed::Overflow::Visible
                    && p.primary.overflow_y == rustomium_style::computed::Overflow::Visible
            })
        {
            style = visible_overflow(&style);
        }
        match style.display {
            Display::None => return Items::None,
            Display::Contents => {
                return self
                    .children_items(node, Some(&es), &style, depth + 1, parent_decor, markers)
                    .into();
            }
            _ => {}
        }
        let Some(el) = self.dom.element(node) else {
            return Items::None;
        };
        let html = el.namespace == Some(Namespace::Html);
        let local = el.local_name.clone();
        let level = level_of(&style);
        let oof = is_out_of_flow(&style);
        // Decorations do not propagate into atomic inlines or out-of-flow boxes.
        let inherited_decor: Arc<[TextDecoration]> = if oof || level == Level::Atomic {
            self.no_decor.clone()
        } else {
            parent_decor.clone()
        };
        let decor = Self::with_own_decorations(&inherited_decor, &style);
        let wrap = |id: BoxId| -> Item {
            if oof {
                Item::OutOfFlow(id)
            } else if level == Level::Block {
                Item::Block(id)
            } else {
                Item::Inline(id)
            }
        };

        // `<wbr>`: a word break opportunity, as a zero width space
        // (HTML §15.3.5).
        if html && &*local == "wbr" && level != Level::Block && !oof {
            let id = self.new_box(
                BoxKind::Text(Arc::from("\u{200b}")),
                Some(node),
                None,
                style,
                Vec::new(),
                decor,
            );
            return Items::One(Item::Inline(id));
        }
        if html && &*local == "br" {
            let id = self.new_box(
                BoxKind::LineBreak,
                Some(node),
                None,
                style,
                Vec::new(),
                decor,
            );
            return Items::One(Item::Inline(id));
        }
        if let Some(replaced) = replaced_of(self.dom, self.intrinsic, node) {
            let internal = matches!(style.display, Display::Internal(_));
            let id = self.new_box(
                BoxKind::Replaced(replaced),
                Some(node),
                None,
                style,
                Vec::new(),
                decor,
            );
            // Replaced elements with a layout-internal display (`img {
            // display: table-cell }`) are inline (CSS Display 3 §2.4), as
            // in browsers.
            if !oof && internal {
                return Items::One(Item::Inline(id));
            }
            return Items::One(wrap(id));
        }

        if depth >= MAX_DEPTH {
            // Flatten the rest of the subtree into inline text (reading
            // the styles of elements that get no memo).
            self.volatile = true;
            return self.flatten_text(node, &style, &decor).into();
        }

        // Flex containers, tables and internal table boxes.
        match style.display {
            Display::Normal {
                inside: DisplayInside::Flex | DisplayInside::WebkitBox,
                ..
            } => {
                let mut none = Vec::new();
                let items =
                    self.children_items(node, Some(&es), &style, depth + 1, &decor, &mut none);
                let id = self.build_flex(Some(node), style, items, &decor, BoxKind::Flex);
                return Items::One(wrap(id));
            }
            Display::Normal {
                inside: DisplayInside::Grid,
                ..
            } => {
                let mut none = Vec::new();
                let items =
                    self.children_items(node, Some(&es), &style, depth + 1, &decor, &mut none);
                let id = self.build_flex(Some(node), style, items, &decor, BoxKind::Grid);
                return Items::One(wrap(id));
            }
            Display::Normal {
                inside: DisplayInside::Table,
                ..
            } => {
                let mut none = Vec::new();
                let items =
                    self.children_items(node, Some(&es), &style, depth + 1, &decor, &mut none);
                let id = self.build_table(Some(node), style, items, &decor);
                return Items::One(wrap(id));
            }
            Display::Internal(internal) => {
                let mut none = Vec::new();
                let items =
                    self.children_items(node, Some(&es), &style, depth + 1, &decor, &mut none);
                let id = match internal {
                    DisplayInternal::TableRowGroup
                    | DisplayInternal::TableHeaderGroup
                    | DisplayInternal::TableFooterGroup => {
                        self.build_row_group(Some(node), style, items, &decor)
                    }
                    DisplayInternal::TableRow => self.build_row(Some(node), style, items, &decor),
                    DisplayInternal::TableCell | DisplayInternal::TableCaption => {
                        let items = self.wrap_table_parts(items, &style, &decor, false);
                        self.finish_container(Some(node), None, style, items, &decor)
                    }
                    DisplayInternal::TableColumnGroup => {
                        let cols = items
                            .into_iter()
                            .filter(|i| {
                                matches!(i, Item::TablePart(id)
                                    if self.tree.get(*id).kind == BoxKind::TableColumn)
                            })
                            .map(Item::id)
                            .collect();
                        self.new_box(
                            BoxKind::TableColumnGroup,
                            Some(node),
                            None,
                            style,
                            cols,
                            decor,
                        )
                    }
                    DisplayInternal::TableColumn => self.new_box(
                        BoxKind::TableColumn,
                        Some(node),
                        None,
                        style,
                        Vec::new(),
                        decor,
                    ),
                };
                // HTML `colspan`/`rowspan` (cells) and `span` (columns).
                // <https://html.spec.whatwg.org/multipage/tables.html#processing-model-1>
                let attr = |n: &str| self.dom.get_attribute(node, n).and_then(parse_html_uint);
                if html {
                    let b = &mut self.tree.boxes[id.index()];
                    match internal {
                        DisplayInternal::TableCell if matches!(&*local, "td" | "th") => {
                            b.span = attr("colspan").map_or(1, |v| v.clamp(1, 1000));
                            b.row_span = attr("rowspan").map_or(1, |v| v.min(65534));
                        }
                        DisplayInternal::TableColumn | DisplayInternal::TableColumnGroup
                            if matches!(&*local, "col" | "colgroup") =>
                        {
                            b.span = attr("span").map_or(1, |v| v.clamp(1, 1000));
                        }
                        _ => {}
                    }
                }
                return Items::One(Item::TablePart(id));
            }
            _ => {}
        }

        let is_list_item = matches!(
            style.display,
            Display::Normal {
                list_item: true,
                ..
            }
        );
        let mut own_markers: Vec<BoxId> = Vec::new();
        let mut inside_marker: Option<BoxId> = None;
        if is_list_item && let Some(m) = self.make_marker(node, &es, counter) {
            if style.list_style_position == ListStylePosition::Inside {
                inside_marker = Some(m);
            } else {
                own_markers.push(m);
            }
        }

        if level == Level::Inline {
            let mut no_markers = Vec::new();
            let mut items =
                self.children_items(node, Some(&es), &style, depth + 1, &decor, &mut no_markers);
            if let Some(m) = inside_marker {
                items.insert(0, Item::Inline(m));
            }
            let items = self.wrap_table_parts(items, &style, &decor, true);
            return self.inline_box_items(node, style, items, decor).into();
        }

        // Block container (block, inline-block, list-item, flow-root, degraded table/flex/grid).
        let mut pending: Vec<BoxId> = if level == Level::Block && !oof {
            std::mem::take(markers)
        } else {
            Vec::new()
        };
        pending.extend(own_markers);
        let mut items =
            self.children_items(node, Some(&es), &style, depth + 1, &decor, &mut pending);
        if let Some(m) = inside_marker {
            items.insert(0, Item::Inline(m));
        }
        if !pending.is_empty() {
            for (i, m) in pending.into_iter().enumerate() {
                items.insert(i, Item::Inline(m));
            }
        }
        let items = self.wrap_table_parts(items, &style, &decor, false);
        let id = self.finish_container(Some(node), None, style, items, &decor);
        Items::One(wrap(id))
    }

    fn make_marker(
        &mut self,
        node: NodeId,
        es: &ElementStyles,
        counter: &mut ListCounter,
    ) -> Option<BoxId> {
        // Ordinal: `li value` resets, otherwise continue from the parent's counter.
        let value = self
            .dom
            .get_attribute(node, "value")
            .and_then(|v| v.trim().parse::<i64>().ok());
        let mut ordinal = counter.advance(value);
        if let Some(v) = self.counters.as_ref().and_then(|c| c.list_item(node)) {
            ordinal = v;
        }

        let style = es.marker.clone().unwrap_or_else(|| {
            let mut s = ComputedValues::inherited_from(&es.primary);
            s.display = Display::INLINE;
            Arc::new(s)
        });
        let content = self
            .counters
            .as_ref()
            .and_then(|c| c.content(node, counters::MARKER))
            .map(str::to_owned)
            .or_else(|| content_text(&style.content));
        self.list_step = Some(ListStep {
            value,
            numbered: (value.is_none() || self.counters.is_some())
                && content.is_none()
                && !matches!(
                    es.primary.list_style_type,
                    ListStyleType::None
                        | ListStyleType::Disc
                        | ListStyleType::Circle
                        | ListStyleType::Square
                        | ListStyleType::String(_)
                ),
        });
        // `::marker { content: none }` generates no marker.
        if matches!(style.content, Content::None) {
            return None;
        }
        let text = match content {
            Some(t) => t,
            None => marker_string(&es.primary.list_style_type, ordinal)?,
        };
        if text.is_empty() {
            return None;
        }
        let marker_decor: Arc<[TextDecoration]> = Arc::from([]);
        let text_id = self.text_box(
            Some(node),
            Some(PseudoElement::Marker),
            &text,
            &style,
            &marker_decor,
        );
        Some(self.new_box(
            BoxKind::Inline,
            Some(node),
            Some(PseudoElement::Marker),
            style,
            vec![text_id],
            marker_decor,
        ))
    }

    /// Items for the children of `parent` (plus its `::before`/`::after`).
    fn children_items(
        &mut self,
        parent: NodeId,
        parent_styles: Option<&ElementStyles>,
        parent_style: &Arc<ComputedValues>,
        depth: usize,
        decor: &Arc<[TextDecoration]>,
        markers: &mut Vec<BoxId>,
    ) -> Vec<Item> {
        let mut items: Vec<Item> = Vec::new();
        if let Some(es) = parent_styles
            && let Some(before) = &es.before
        {
            items.extend(self.pseudo_items(parent, PseudoElement::Before, before, decor));
        }
        let mut counter = self.list_counter_for(parent);
        let mut seen_inline = items.iter().any(|i| self.is_significant(i));
        // The flat tree: a shadow host's children are its shadow root's,
        // a slot's are its assigned nodes.
        let dom = self.dom;
        for c in dom.flat_children(parent) {
            match dom.data(c) {
                NodeData::Text(t) => {
                    if t.is_empty() {
                        continue;
                    }
                    let id = self.text_box(Some(c), None, t, parent_style, decor);
                    let item = Item::Inline(id);
                    if self.is_significant(&item) {
                        seen_inline = true;
                    }
                    items.push(item);
                }
                // Top-layer elements are laid out as children of the root.
                NodeData::Element(_) if self.dom.in_top_layer(c) => {}
                NodeData::Element(_) => {
                    let new_items = if seen_inline {
                        let mut none = Vec::new();
                        self.element_items(c, depth, decor, &mut none, &mut counter)
                    } else {
                        self.element_items(c, depth, decor, markers, &mut counter)
                    };
                    for item in new_items {
                        if self.is_significant(&item) {
                            seen_inline = true;
                        }
                        items.push(item);
                    }
                }
                _ => {}
            }
        }
        if let Some(es) = parent_styles
            && let Some(after) = &es.after
        {
            items.extend(self.pseudo_items(parent, PseudoElement::After, after, decor));
        }
        items
    }

    fn list_counter_for(&self, parent: NodeId) -> ListCounter {
        if !self.dom.is_html_element(parent, "ol") {
            return ListCounter::default();
        }
        let reversed = self.dom.has_attribute(parent, "reversed");
        let start = self
            .dom
            .get_attribute(parent, "start")
            .and_then(|v| v.trim().parse::<i64>().ok());
        if reversed {
            // The initial value of a reversed counter (CSS Lists 3
            // §4.4.2): each item decrements it, up to the first `value`.
            let initial = || {
                let (mut num, mut last) = (0i64, 0i64);
                for c in self
                    .dom
                    .element_children(parent)
                    .filter(|&c| self.dom.is_html_element(c, "li"))
                {
                    last = 1;
                    if let Some(v) = self
                        .dom
                        .get_attribute(c, "value")
                        .and_then(|v| v.trim().parse::<i64>().ok())
                    {
                        num = num.saturating_add(v);
                        break;
                    }
                    num += 1;
                }
                num.saturating_add(last) - 1
            };
            ListCounter {
                next: Some(start.unwrap_or_else(initial)),
                step: -1,
            }
        } else {
            ListCounter {
                next: Some(start.unwrap_or(1)),
                step: 1,
            }
        }
    }

    fn pseudo_items(
        &mut self,
        node: NodeId,
        pseudo: PseudoElement,
        style: &Arc<ComputedValues>,
        parent_decor: &Arc<[TextDecoration]>,
    ) -> Vec<Item> {
        if matches!(style.display, Display::None) {
            return Vec::new();
        }
        let slot = match pseudo {
            PseudoElement::Before => counters::BEFORE,
            _ => counters::AFTER,
        };
        let resolved = self
            .counters
            .as_ref()
            .and_then(|c| c.content(node, slot))
            .map(str::to_owned);
        let Some(text) = resolved.or_else(|| content_text(&style.content)) else {
            return Vec::new();
        };
        let level = level_of(style);
        let oof = is_out_of_flow(style);
        let inherited: Arc<[TextDecoration]> = if oof || level == Level::Atomic {
            self.no_decor.clone()
        } else {
            parent_decor.clone()
        };
        let decor = Self::with_own_decorations(&inherited, style);
        let mut children = Vec::new();
        if !text.is_empty() {
            children.push(self.text_box(Some(node), Some(pseudo), &text, style, &decor));
        }
        if level == Level::Inline || matches!(style.display, Display::Contents) {
            let id = self.new_box(
                BoxKind::Inline,
                Some(node),
                Some(pseudo),
                style.clone(),
                children,
                decor,
            );
            return vec![Item::Inline(id)];
        }
        let id = self.new_box(
            BoxKind::InlineFlow,
            Some(node),
            Some(pseudo),
            style.clone(),
            children,
            decor,
        );
        vec![if oof {
            Item::OutOfFlow(id)
        } else if level == Level::Block {
            Item::Block(id)
        } else {
            Item::Inline(id)
        }]
    }

    /// Creates the inline box for `node`, splitting it around block-level
    /// children (CSS 2 §9.2.1.1).
    fn inline_box_items(
        &mut self,
        node: NodeId,
        style: Arc<ComputedValues>,
        items: Vec<Item>,
        decor: Arc<[TextDecoration]>,
    ) -> Vec<Item> {
        if !items.iter().any(|i| matches!(i, Item::Block(_))) {
            let children = items
                .iter()
                .map(|i| match i {
                    Item::Inline(id)
                    | Item::Block(id)
                    | Item::OutOfFlow(id)
                    | Item::TablePart(id) => *id,
                })
                .collect();
            let id = self.new_box(BoxKind::Inline, Some(node), None, style, children, decor);
            return vec![Item::Inline(id)];
        }
        let mut out = Vec::new();
        let mut run: Vec<BoxId> = Vec::new();
        let mut parts: Vec<usize> = Vec::new();
        for item in items {
            match item {
                Item::Inline(id) | Item::OutOfFlow(id) | Item::TablePart(id) => run.push(id),
                Item::Block(id) => {
                    let part = self.new_box(
                        BoxKind::Inline,
                        Some(node),
                        None,
                        style.clone(),
                        std::mem::take(&mut run),
                        decor.clone(),
                    );
                    parts.push(out.len());
                    out.push(Item::Inline(part));
                    out.push(Item::Block(id));
                }
            }
        }
        let part = self.new_box(BoxKind::Inline, Some(node), None, style, run, decor);
        parts.push(out.len());
        out.push(Item::Inline(part));
        let n = parts.len();
        for (k, &idx) in parts.iter().enumerate() {
            if let Item::Inline(id) = out[idx] {
                let b = &mut self.tree.boxes[id.index()];
                b.first_part = k == 0;
                b.last_part = k + 1 == n;
            }
        }
        out
    }

    /// Creates a block container, wrapping inline runs in anonymous blocks
    /// when block-level children are present (CSS 2 §9.2.1.1).
    fn finish_container(
        &mut self,
        node: Option<NodeId>,
        pseudo: Option<PseudoElement>,
        style: Arc<ComputedValues>,
        items: Vec<Item>,
        decor: &Arc<[TextDecoration]>,
    ) -> BoxId {
        let has_block = items.iter().any(|i| matches!(i, Item::Block(_)));
        if !has_block {
            let children = items
                .iter()
                .map(|i| match i {
                    Item::Inline(id)
                    | Item::Block(id)
                    | Item::OutOfFlow(id)
                    | Item::TablePart(id) => *id,
                })
                .collect();
            return self.new_box(
                BoxKind::InlineFlow,
                node,
                pseudo,
                style,
                children,
                decor.clone(),
            );
        }
        let mut children: Vec<BoxId> = Vec::new();
        let mut run: Vec<Item> = Vec::new();
        for item in items {
            match item {
                Item::Block(id) => {
                    self.flush_run(&mut run, &mut children, &style, decor);
                    children.push(id);
                }
                Item::OutOfFlow(id) if run.is_empty() => children.push(id),
                other => run.push(other),
            }
        }
        self.flush_run(&mut run, &mut children, &style, decor);
        self.new_box(
            BoxKind::BlockFlow,
            node,
            pseudo,
            style,
            children,
            decor.clone(),
        )
    }

    fn flush_run(
        &mut self,
        run: &mut Vec<Item>,
        children: &mut Vec<BoxId>,
        parent_style: &Arc<ComputedValues>,
        decor: &Arc<[TextDecoration]>,
    ) {
        if run.is_empty() {
            return;
        }
        let items = std::mem::take(run);
        if items.iter().any(|i| self.is_significant(i)) {
            let mut anon = ComputedValues::inherited_from(parent_style);
            anon.display = Display::BLOCK;
            // `text-overflow` of a parent clipping overflow applies to the
            // lines of its anonymous blocks.
            if parent_style.overflow_x != rustomium_style::computed::Overflow::Visible {
                anon.text_overflow = parent_style.text_overflow.clone();
            }
            let ids = items
                .iter()
                .map(|i| match i {
                    Item::Inline(id)
                    | Item::Block(id)
                    | Item::OutOfFlow(id)
                    | Item::TablePart(id) => *id,
                })
                .collect();
            let id = self.new_box(
                BoxKind::InlineFlow,
                None,
                None,
                Arc::new(anon),
                ids,
                decor.clone(),
            );
            children.push(id);
        } else {
            for item in items {
                if let Item::OutOfFlow(id) = item {
                    children.push(id);
                }
            }
        }
    }

    /// Whether `id` is a table cell box.
    fn is_cell(&self, id: BoxId) -> bool {
        let b = self.tree.get(id);
        b.is_block_container()
            && matches!(
                b.style.display,
                Display::Internal(DisplayInternal::TableCell)
            )
    }

    /// Wraps runs of misparented internal table boxes in anonymous tables
    /// (CSS 2 §17.2.1 rule 3; an `inline-table` when the parent is inline).
    fn wrap_table_parts(
        &mut self,
        items: Vec<Item>,
        parent: &Arc<ComputedValues>,
        decor: &Arc<[TextDecoration]>,
        inline: bool,
    ) -> Vec<Item> {
        if !items.iter().any(|i| matches!(i, Item::TablePart(_))) {
            return items;
        }
        let mut out = Vec::with_capacity(items.len());
        let mut run: Vec<Item> = Vec::new();
        for item in items {
            match item {
                Item::TablePart(_) => run.push(item),
                Item::Inline(_) if !run.is_empty() && !self.is_significant(&item) => run.push(item),
                other => {
                    self.flush_table_run(&mut run, &mut out, parent, decor, inline);
                    out.push(other);
                }
            }
        }
        self.flush_table_run(&mut run, &mut out, parent, decor, inline);
        out
    }

    fn flush_table_run(
        &mut self,
        run: &mut Vec<Item>,
        out: &mut Vec<Item>,
        parent: &Arc<ComputedValues>,
        decor: &Arc<[TextDecoration]>,
        inline: bool,
    ) {
        if run.is_empty() {
            return;
        }
        // White space after the last part stays outside the table.
        let mut trailing = Vec::new();
        while let Some(last) = run.last() {
            if matches!(last, Item::TablePart(_)) {
                break;
            }
            if let Some(t) = run.pop() {
                trailing.push(t);
            }
        }
        let display = Display::Normal {
            outside: if inline {
                DisplayOutside::Inline
            } else {
                DisplayOutside::Block
            },
            inside: DisplayInside::Table,
            list_item: false,
        };
        let style = anon_style(parent, display);
        let id = self.build_table(None, style, std::mem::take(run), decor);
        out.push(if inline {
            Item::Inline(id)
        } else {
            Item::Block(id)
        });
        out.extend(trailing.into_iter().rev());
    }

    /// A flex container: in-flow children become flex items; contiguous
    /// runs of inline content are wrapped in anonymous block flex items
    /// (white space alone generates none). CSS Flexbox 1 §4; grid
    /// containers (`kind` = [`BoxKind::Grid`]) work the same way (CSS Grid 2 §6).
    fn build_flex(
        &mut self,
        node: Option<NodeId>,
        style: Arc<ComputedValues>,
        items: Vec<Item>,
        decor: &Arc<[TextDecoration]>,
        kind: BoxKind,
    ) -> BoxId {
        let items = self.wrap_table_parts(items, &style, decor, false);
        let mut children = Vec::new();
        let mut run: Vec<Item> = Vec::new();
        for item in items {
            match item {
                Item::Inline(_) => run.push(item),
                Item::OutOfFlow(id) if run.is_empty() => children.push(id),
                Item::OutOfFlow(_) => run.push(item),
                Item::Block(id) | Item::TablePart(id) => {
                    self.flush_run(&mut run, &mut children, &style, decor);
                    children.push(id);
                }
            }
        }
        self.flush_run(&mut run, &mut children, &style, decor);
        self.new_box(kind, node, None, style, children, decor.clone())
    }

    /// A table box with anonymous rows/cells generated for misparented
    /// content (CSS 2 §17.2.1 rules 1–2).
    fn build_table(
        &mut self,
        node: Option<NodeId>,
        style: Arc<ComputedValues>,
        items: Vec<Item>,
        decor: &Arc<[TextDecoration]>,
    ) -> BoxId {
        let items = self.drop_table_white_space(items);
        let mut children = Vec::new();
        let mut run: Vec<Item> = Vec::new();
        for item in items {
            match item {
                Item::TablePart(id) if !self.is_cell(id) => {
                    self.flush_anon_row(&mut run, &mut children, &style, decor);
                    children.push(id);
                }
                // Absolutely positioned children are not table parts and are
                // never wrapped in anonymous rows/cells (CSS Tables 3 §3.3);
                // table layout places them as out-of-flow boxes.
                Item::OutOfFlow(id) if self.tree.get(id).is_absolutely_positioned() => {
                    children.push(id);
                }
                Item::Inline(_) if run.is_empty() && !self.is_significant(&item) => {}
                other => run.push(other),
            }
        }
        self.flush_anon_row(&mut run, &mut children, &style, decor);
        self.new_box(BoxKind::Table, node, None, style, children, decor.clone())
    }

    fn flush_anon_row(
        &mut self,
        run: &mut Vec<Item>,
        children: &mut Vec<BoxId>,
        parent: &Arc<ComputedValues>,
        decor: &Arc<[TextDecoration]>,
    ) {
        if run.is_empty() {
            return;
        }
        let items = std::mem::take(run);
        if !items.iter().any(|i| self.is_significant(i)) {
            return;
        }
        let style = anon_style(parent, Display::Internal(DisplayInternal::TableRow));
        let id = self.build_row(None, style, items, decor);
        children.push(id);
    }

    /// A row group: children are rows; other content goes into anonymous rows.
    fn build_row_group(
        &mut self,
        node: Option<NodeId>,
        style: Arc<ComputedValues>,
        items: Vec<Item>,
        decor: &Arc<[TextDecoration]>,
    ) -> BoxId {
        let items = self.drop_table_white_space(items);
        let mut children = Vec::new();
        let mut run: Vec<Item> = Vec::new();
        for item in items {
            match item {
                Item::TablePart(id) if self.tree.get(id).kind == BoxKind::TableRow => {
                    self.flush_anon_row(&mut run, &mut children, &style, decor);
                    children.push(id);
                }
                // Out of flow, never wrapped (see `build_table`).
                Item::OutOfFlow(id) if self.tree.get(id).is_absolutely_positioned() => {
                    children.push(id);
                }
                Item::Inline(_) if run.is_empty() && !self.is_significant(&item) => {}
                other => run.push(other),
            }
        }
        self.flush_anon_row(&mut run, &mut children, &style, decor);
        self.new_box(
            BoxKind::TableRowGroup,
            node,
            None,
            style,
            children,
            decor.clone(),
        )
    }

    /// A row: children are cells; other content goes into anonymous cells.
    fn build_row(
        &mut self,
        node: Option<NodeId>,
        style: Arc<ComputedValues>,
        items: Vec<Item>,
        decor: &Arc<[TextDecoration]>,
    ) -> BoxId {
        let items = self.drop_table_white_space(items);
        let mut children = Vec::new();
        let mut run: Vec<Item> = Vec::new();
        for item in items {
            match item {
                Item::TablePart(id) if self.is_cell(id) => {
                    self.flush_anon_cell(&mut run, &mut children, &style, decor);
                    children.push(id);
                }
                // Out of flow, never wrapped (see `build_table`).
                Item::OutOfFlow(id) if self.tree.get(id).is_absolutely_positioned() => {
                    children.push(id);
                }
                Item::Inline(_) if run.is_empty() && !self.is_significant(&item) => {}
                other => run.push(other),
            }
        }
        self.flush_anon_cell(&mut run, &mut children, &style, decor);
        self.new_box(
            BoxKind::TableRow,
            node,
            None,
            style,
            children,
            decor.clone(),
        )
    }

    fn flush_anon_cell(
        &mut self,
        run: &mut Vec<Item>,
        children: &mut Vec<BoxId>,
        parent: &Arc<ComputedValues>,
        decor: &Arc<[TextDecoration]>,
    ) {
        if run.is_empty() {
            return;
        }
        let items = std::mem::take(run);
        if !items.iter().any(|i| self.is_significant(i)) {
            return;
        }
        let style = anon_style(parent, Display::Internal(DisplayInternal::TableCell));
        let items = self.wrap_table_parts(items, &style, decor, false);
        let id = self.finish_container(None, None, style, items, decor);
        children.push(id);
    }

    /// Flattens the subtree of `node` into inline text boxes (depth limit).
    fn flatten_text(
        &mut self,
        node: NodeId,
        style: &Arc<ComputedValues>,
        decor: &Arc<[TextDecoration]>,
    ) -> Vec<Item> {
        let mut items = Vec::new();
        let texts: Vec<(NodeId, String)> = self
            .dom
            .descendants(node)
            .filter_map(|d| match self.dom.data(d) {
                NodeData::Text(t) if !t.is_empty() => Some((d, t.clone())),
                _ => None,
            })
            .collect();
        for (d, t) in texts {
            let hidden = self
                .dom
                .parent(d)
                .and_then(|p| self.styles.element_styles(p))
                .is_some_and(|s| matches!(s.primary.display, Display::None));
            if hidden {
                continue;
            }
            let id = self.text_box(Some(d), None, &t, style, decor);
            items.push(Item::Inline(id));
        }
        let id = self.new_box(
            BoxKind::Inline,
            Some(node),
            None,
            style.clone(),
            items
                .iter()
                .map(|i| match i {
                    Item::Inline(id)
                    | Item::Block(id)
                    | Item::OutOfFlow(id)
                    | Item::TablePart(id) => *id,
                })
                .collect(),
            decor.clone(),
        );
        vec![Item::Inline(id)]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn marker_strings() {
        assert_eq!(
            marker_string(&ListStyleType::Decimal, 3).as_deref(),
            Some("3. ")
        );
        assert_eq!(
            marker_string(&ListStyleType::LowerAlpha, 28).as_deref(),
            Some("ab. ")
        );
        assert_eq!(
            marker_string(&ListStyleType::UpperRoman, 1994).as_deref(),
            Some("MCMXCIV. ")
        );
        assert_eq!(
            marker_string(&ListStyleType::DecimalLeadingZero, 7).as_deref(),
            Some("07. ")
        );
        assert_eq!(marker_string(&ListStyleType::None, 1), None);
    }

    #[test]
    fn symbols_counter_styles() {
        use rustomium_style::computed::{CounterSymbols, SymbolsType as T};
        let s = |kind, syms: &[&str]| {
            ListStyleType::Symbols(Arc::new(CounterSymbols {
                kind,
                symbols: syms.iter().map(|&x| Arc::from(x)).collect(),
            }))
        };
        let texts = |k: &ListStyleType, ns: &[i64]| {
            ns.iter()
                .map(|&n| counter_text(k, n))
                .collect::<Vec<_>>()
                .join(",")
        };
        assert_eq!(texts(&s(T::Cyclic, &["a", "b"]), &[1, 2, 3, 0]), "a,b,a,b");
        assert_eq!(texts(&s(T::Fixed, &["a", "b"]), &[1, 2, 3, 0]), "a,b,3,0");
        assert_eq!(
            texts(&s(T::Symbolic, &["*", "+"]), &[1, 2, 3, 4, 0]),
            "*,+,**,++,0"
        );
        assert_eq!(
            texts(&s(T::Alphabetic, &["a", "b"]), &[1, 2, 3, 6, 0]),
            "a,b,aa,bb,0"
        );
        assert_eq!(
            texts(&s(T::Numeric, &["0", "1"]), &[0, 1, 2, 5, -2]),
            "0,1,10,101,-10"
        );
        assert_eq!(
            marker_string(&s(T::Cyclic, &["x"]), 4).as_deref(),
            Some("x ")
        );
    }

    #[test]
    fn dimension_attribute_parsing() {
        assert_eq!(parse_dimension("100"), Some(100.0));
        assert_eq!(parse_dimension(" 50px"), Some(50.0));
        assert_eq!(parse_dimension("abc"), None);
    }
}
