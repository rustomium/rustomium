//! Per-layout-pass state: the box tree, the font context and caches.

use std::collections::HashMap;
use std::rc::Rc;
use std::sync::Arc;

use rustomium_style::computed::ComputedValues;
use rustomium_text::{FontContext, FontMetrics, TextStyle};

use crate::box_tree::{BoxId, BoxTree};
use crate::fonts::text_style;
use crate::inline::Prepared;

/// Text style and primary-font metrics of a computed `Font`.
#[derive(Debug)]
pub(crate) struct FontInfo {
    pub(crate) style: TextStyle,
    pub(crate) metrics: FontMetrics,
}

impl FontInfo {
    /// `normal` line height (ascent + descent + line gap).
    pub(crate) fn normal_line_height(&self) -> f32 {
        self.metrics.line_height()
    }
}

/// Min-content and max-content inline sizes of a box's border box.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub(crate) struct IntrinsicSizes {
    pub(crate) min: f32,
    pub(crate) max: f32,
}

/// A map by box (with the fast hasher of ids).
pub(crate) type BoxMap<V> =
    HashMap<BoxId, V, std::hash::BuildHasherDefault<rustomium_dom::NodeIdHasher>>;

pub(crate) struct LayoutContext<'a> {
    pub(crate) tree: &'a BoxTree,
    pub(crate) fonts: &'a mut FontContext,

    font_cache: HashMap<usize, Rc<FontInfo>>,
    pub(crate) intrinsic_cache: BoxMap<IntrinsicSizes>,
    pub(crate) prepared_cache: BoxMap<Rc<Prepared>>,
    pub(crate) table_cache: BoxMap<Rc<crate::table::TableData>>,
    /// See `flex::depends_on_definite_height`.
    pub(crate) height_dependency: BoxMap<bool>,
    /// Tracks a parent grid passes to a subgrid (rows, columns) while the
    /// subgrid item is laid out (see `grid`).
    pub(crate) subgrid: BoxMap<[Option<Rc<crate::grid::SubgridAxis>>; 2]>,
    /// Row contributions a row subgrid's measuring layout leaves for its
    /// parent grid (see `grid`).
    pub(crate) subgrid_rows: BoxMap<Vec<crate::grid::Contrib>>,
    /// Fieldset legend gaps (see `FragmentTree::legend_gaps`).
    pub(crate) legend_gaps: HashMap<rustomium_dom::NodeId, crate::fragment::LegendGap>,
    /// Kept layouts (incremental relayout; see `incremental`).
    pub(crate) incremental: Option<crate::incremental::PassState<'a>>,
    /// Writing modes of a document with vertical ones (see `writing_mode`).
    pub(crate) wm: Option<Rc<crate::writing_mode::WmInfo>>,
    /// Content sizes of boxes with orthogonal contents (see `writing_mode`).
    /// (Keyed by the available inline size, `orthogonal_avail`.)
    pub(crate) orthogonal_sizes: HashMap<(BoxId, Option<u32>), IntrinsicSizes>,
    /// While intrinsic sizes of the contents of a box with a definite
    /// block size are measured: that size (the available inline size of
    /// orthogonal flows inside).
    pub(crate) orthogonal_avail: Option<f32>,
    /// The anchors of a document that uses anchor positioning (see
    /// `anchor`).
    pub(crate) anchors: Option<Rc<crate::anchor::AnchorIndex>>,
}

impl<'a> LayoutContext<'a> {
    pub(crate) fn new(tree: &'a BoxTree, fonts: &'a mut FontContext) -> Self {
        Self {
            tree,
            fonts,

            font_cache: HashMap::new(),
            intrinsic_cache: BoxMap::default(),
            prepared_cache: BoxMap::default(),
            table_cache: BoxMap::default(),
            height_dependency: BoxMap::default(),
            subgrid: BoxMap::default(),
            subgrid_rows: BoxMap::default(),
            legend_gaps: HashMap::new(),
            incremental: None,
            wm: None,
            orthogonal_sizes: HashMap::new(),
            orthogonal_avail: None,
            anchors: None,
        }
    }

    /// Font information for `style.font` (cached per `Arc<Font>` identity;
    /// styles outlive the layout pass, so pointers are stable).
    pub(crate) fn font_info(&mut self, style: &ComputedValues) -> Rc<FontInfo> {
        let key = Arc::as_ptr(&style.font) as *const () as usize;
        if let Some(info) = self.font_cache.get(&key) {
            return info.clone();
        }
        let ts = text_style(&style.font);
        let mut metrics = self.fonts.metrics(&ts);
        // Whole-pixel ascent, descent and line gap, as Blink does
        // (`SimpleFontData`), so `line-height: normal` lines and the boxes
        // after them sit on the pixel grid and paint without seams.
        metrics.ascent = metrics.ascent.round();
        metrics.descent = metrics.descent.round();
        metrics.line_gap = metrics.line_gap.round();
        let info = Rc::new(FontInfo { style: ts, metrics });
        self.font_cache.insert(key, info.clone());
        info
    }

    /// The used `line-height` of `style` in px.
    pub(crate) fn line_height(&mut self, style: &ComputedValues) -> f32 {
        let info = self.font_info(style);
        let lh = style.line_height_px(info.normal_line_height());
        if lh.is_finite() { lh.max(0.0) } else { 0.0 }
    }
}

impl std::fmt::Debug for LayoutContext<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LayoutContext")
            .field("boxes", &self.tree.len())
            .finish_non_exhaustive()
    }
}
