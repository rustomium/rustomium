//! Paged media: cutting a laid-out document into pages for printing
//! (CSS Fragmentation 3 in a paged context, CSS Paged Media 3).
//!
//! The document is laid out as usual with the page area as the viewport
//! (one tall "column"); [`paginate`] then reuses the column machinery of
//! [`crate::multicol`] with page rules:
//!
//! - forced breaks: `break-before` / `break-after` `page`, `left`,
//!   `right`, `recto`, `verso`, `always`, `all` (not `column`);
//! - avoided breaks: `avoid`, `avoid-page`, `break-inside: avoid |
//!   avoid-page`, `orphans` and `widows`;
//! - tables (and their row groups) break between rows; a table's
//!   `table-header-group` repeats at the top of each page the table
//!   continues on (the page leaves room for it);
//! - boxes split across pages are sliced (`box-decoration-break: slice`)
//!   and margins at a break are truncated;
//! - boxes fixed to the viewport repeat on every page.
//!
//! Each page is a [`FragmentTree`] of its own in the coordinates of the
//! page area, ready to be painted.

use crate::fragment::{Fragment, FragmentTree};
use crate::geom::Size;
use crate::multicol::{self, Breaks};

/// Most pages made.
pub const MAX_PAGES: usize = 2000;

/// Cuts `tree` (laid out with the page area as its viewport) into pages of
/// height `page_height`: at least one, at most `max_pages`.
pub fn paginate(tree: &FragmentTree, page_height: f32, max_pages: usize) -> Vec<FragmentTree> {
    let page_height = if page_height.is_finite() && page_height >= 1.0 {
        page_height
    } else {
        1.0
    };
    let max_pages = max_pages.clamp(1, MAX_PAGES);
    let root = &tree.root;
    let (fixed, flow): (Vec<Fragment>, Vec<Fragment>) = root
        .children
        .iter()
        .cloned()
        .partition(crate::fixed::is_viewport_fixed);
    let mut breaks = Breaks::default();
    multicol::collect_page_breaks(&flow, &root.style, &mut breaks);
    let mut spans = breaks.fill(page_height);
    spans.truncate(max_pages);
    if spans.is_empty() {
        spans.push((0.0, 0.0));
    }
    let per = multicol::distribute_pages(&flow, &spans, page_height);
    let size = Size::new(tree.viewport.width, page_height);
    per.into_iter()
        .map(|mut children| {
            // Fixed boxes on every page (moved back from the scroll
            // offset they were last placed at).
            for f in &fixed {
                let mut f = f.clone();
                f.translate(-tree.fixed_scroll.x, -tree.fixed_scroll.y);
                children.push(f);
            }
            let mut root = root.clone();
            root.rect.height = page_height;
            root.children = children.into();
            FragmentTree {
                root,
                viewport: size,
                document_size: size,
                canvas_background: tree.canvas_background,
                legend_gaps: tree.legend_gaps.clone(),
                top_layer: tree.top_layer.clone(),
                fixed_scroll: crate::geom::Point::new(0.0, 0.0),
            }
        })
        .collect()
}
