//! Printing the live document (docs/design-printing.md §3).
//!
//! The browser asks with [`crate::ToRenderer::PrintLayout`]: the engine of
//! the top document styles it for print (`@media print`), resolves its
//! `@page` rules, lays it out with the page area as the viewport, cuts the
//! result into pages ([`rustomium_layout::paginate`]) and paints each page
//! into a display list in page coordinates (CSS px, the page box's top
//! left at the origin), with the page's links. Then it goes back to the
//! screen styles and layout. Nothing is fetched again: form input,
//! script changes and the results of POST requests print as they are.
//! `beforeprint` and `afterprint` fire around the print session
//! ([`crate::ToRenderer::PrintBegin`], [`crate::ToRenderer::PrintEnd`]).

use std::sync::Arc;

use rustomium_dom::{Dom, NodeId};
use rustomium_gfx::transfer::WireList;
use rustomium_gfx::{Affine, Color, DisplayList, Point, Rect, Shape};
use rustomium_layout::{Fragment, FragmentTree, Rect as LRect};
use rustomium_style::page::{PageRule, PageSize, page_rules, page_style};
use rustomium_text::TextStyle;
use rustomium_url::Url;
use serde::{Deserialize, Serialize};

use crate::engine::Engine;
use crate::protocol::Viewport;

/// Most pages printed.
pub const MAX_PRINT_PAGES: usize = 500;
/// Largest page side accepted, in CSS px (about 2.6 m).
pub const MAX_PAGE_SIDE: f32 = 10_000.0;
/// Most links reported per page.
pub const MAX_PAGE_LINKS: usize = 2_000;
/// Longest link URL reported.
pub const MAX_LINK_URL: usize = 8_192;
/// CSS px per inch.
const PX_PER_IN: f32 = 96.0;
/// A4 in CSS px.
pub const A4: (f32, f32) = (210.0 / 25.4 * PX_PER_IN, 297.0 / 25.4 * PX_PER_IN);
/// The default page margins: 1 cm.
pub const DEFAULT_MARGIN: f32 = PX_PER_IN / 2.54;

/// Page margins chosen in the print preview.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub enum PrintMargins {
    /// The document's (`@page` margins), else [`DEFAULT_MARGIN`].
    Default,
    /// These margins in CSS px: top, right, bottom, left.
    Custom([f32; 4]),
}

/// What the browser asks the renderer to print.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PrintSettings {
    /// The paper size in CSS px (portrait); `None`: the document's
    /// (`@page size`), else `default_paper`.
    pub paper: Option<(f32, f32)>,
    /// The paper of the destination when neither the user nor the document
    /// chose one.
    pub default_paper: (f32, f32),
    /// Landscape (`Some(true)`) or portrait; `None`: as the document's
    /// `@page size` says, else portrait.
    pub landscape: Option<bool>,
    /// The margins.
    pub margins: PrintMargins,
    /// Scale of the content (1 = 100 %), 0.1–4.
    pub scale: f32,
    /// Print background colours and images.
    pub backgrounds: bool,
    /// Headers and footers: the date to show (title, URL and page numbers
    /// come from the document); `None`: none.
    pub header_footer: Option<String>,
}

impl Default for PrintSettings {
    fn default() -> Self {
        PrintSettings {
            paper: None,
            default_paper: A4,
            landscape: None,
            margins: PrintMargins::Default,
            scale: 1.0,
            backgrounds: false,
            header_footer: None,
        }
    }
}

impl PrintSettings {
    /// The settings with finite values in their ranges.
    pub fn sanitized(mut self) -> PrintSettings {
        let side = |v: f32| {
            if v.is_finite() {
                v.clamp(10.0, MAX_PAGE_SIDE)
            } else {
                A4.0
            }
        };
        let size = |(w, h): (f32, f32)| (side(w), side(h));
        self.paper = self.paper.map(size);
        self.default_paper = size(self.default_paper);
        self.scale = if self.scale.is_finite() {
            self.scale.clamp(0.1, 4.0)
        } else {
            1.0
        };
        if let PrintMargins::Custom(m) = &mut self.margins {
            for v in m.iter_mut() {
                *v = if v.is_finite() {
                    v.clamp(0.0, MAX_PAGE_SIDE)
                } else {
                    0.0
                };
            }
        }
        if let Some(d) = &mut self.header_footer {
            *d = d.chars().take(128).collect();
        }
        self
    }
}

/// Where a link on a printed page goes.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum PrintLinkTarget {
    /// Another document (an absolute URL).
    Url(String),
    /// A place in the printed document: page index and y in page px.
    Page(u32, f32),
}

/// A link on a printed page.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PrintLink {
    /// The link's box in page px.
    pub rect: Rect,
    /// Where it goes.
    pub target: PrintLinkTarget,
}

/// One printed page (or part of it, see [`PrintedPage::last_part`]).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PrintedPage {
    /// The page box size in CSS px.
    pub size: (f32, f32),
    /// The page's display list (page px, origin at the top left of the
    /// page box), encoded with the job's own encoder.
    pub list: WireList,
    /// The page's links (in the last part).
    pub links: Vec<PrintLink>,
    /// Whether this is the page's last part: when the encoder left images
    /// for a later frame, the page is encoded again and sent in more
    /// parts; the browser decodes them in order and keeps the last.
    pub last_part: bool,
}

/// What a print layout produced.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct PrintInfo {
    /// Pages printed.
    pub pages: u32,
    /// The document's title.
    pub title: String,
    /// The document's URL.
    pub url: String,
    /// Whether the document has a selection.
    pub has_selection: bool,
    /// The page size the document asks for (`@page size`), CSS px.
    pub page_size: Option<(f32, f32)>,
}

/// A page laid out and painted by [`Engine::print_pages`].
pub(crate) struct PageOut {
    pub(crate) size: (f32, f32),
    pub(crate) list: DisplayList,
    pub(crate) links: Vec<PrintLink>,
}

/// What the document is, for headers and footers and links.
pub(crate) struct PrintDocument<'a> {
    pub(crate) title: &'a str,
    pub(crate) url: &'a Url,
    pub(crate) base: &'a Url,
    pub(crate) scripting: bool,
}

/// The page box size and margins of page `index` for `settings` and the
/// document's `rules`.
fn page_box(
    settings: &PrintSettings,
    rules: &[Arc<PageRule>],
    index: usize,
) -> ((f32, f32), [f32; 4]) {
    let style = page_style(rules, index);
    let mut size = match (settings.paper, style.size) {
        (Some(p), _) => p,
        (None, Some(PageSize::Size(w, h))) => (w, h),
        _ => settings.default_paper,
    };
    let landscape = match (settings.landscape, style.size) {
        (Some(l), _) => Some(l),
        (None, Some(PageSize::Orientation(l))) => Some(l),
        _ => None,
    };
    match landscape {
        Some(true) if size.0 < size.1 => size = (size.1, size.0),
        Some(false) if size.0 > size.1 => size = (size.1, size.0),
        _ => {}
    }
    let size = (
        size.0.clamp(10.0, MAX_PAGE_SIDE),
        size.1.clamp(10.0, MAX_PAGE_SIDE),
    );
    let mut margins = match settings.margins {
        PrintMargins::Default => style.margins_px(size, [DEFAULT_MARGIN; 4]),
        PrintMargins::Custom(m) => m,
    };
    // (At least 10 px of page area each way.)
    for (i, m) in margins.iter_mut().enumerate() {
        let side = if i % 2 == 1 { size.0 } else { size.1 };
        *m = if m.is_finite() {
            m.clamp(0.0, (side - 10.0) / 2.0)
        } else {
            0.0
        };
    }
    (size, margins)
}

impl Engine {
    /// The `@page` rules of `document` for print media.
    fn print_page_rules(
        &mut self,
        dom: &Dom,
        document: NodeId,
        scripting: bool,
    ) -> Vec<Arc<PageRule>> {
        let sheets: Vec<Arc<rustomium_style::stylesheet::Stylesheet>> = self
            .stylist
            .document_stylesheets(dom, document)
            .into_iter()
            .map(|s| s.sheet)
            .collect();
        let media = rustomium_style::media::MediaContext::new(
            crate::document::device(self.viewport),
            scripting,
        );
        page_rules(&sheets, &media)
    }

    /// Lays `document` out for print with `settings` and paints its pages
    /// (see the module documentation); the engine is back to the screen
    /// styles and layout on return (the next frame restyles).
    pub(crate) fn print_pages(
        &mut self,
        dom: &Dom,
        document: NodeId,
        settings: &PrintSettings,
        doc: &PrintDocument<'_>,
    ) -> (Vec<PageOut>, PrintInfo) {
        let saved = (self.viewport, self.scroll);
        let was_print = rustomium_style::media::print_media();
        rustomium_style::media::set_print_media(true);
        // (Paper does not wait for web fonts.)
        if self.fonts.borrow_mut().set_unseen_families(Vec::new()) {
            self.invalidate_fonts();
        }
        self.invalidate_style();
        let rules = self.print_page_rules(dom, document, doc.scripting);
        let asked = match page_style(&rules, 0).size {
            Some(PageSize::Size(w, h)) => Some((w, h)),
            _ => None,
        };
        // (The first page's box sizes the layout of every page: all pages
        // have the same page area width.)
        let (size, margins) = page_box(settings, &rules, 0);
        let scale = settings.scale;
        let area = (
            (size.0 - margins[1] - margins[3]).max(10.0),
            (size.1 - margins[0] - margins[2]).max(10.0),
        );
        self.viewport = Viewport {
            width: area.0 / scale,
            height: area.1 / scale,
            scale: saved.0.scale,
            dark: false,
        }
        .sanitized();
        self.scroll = (0.0, 0.0);
        let tree = self.ensure_layout(dom, document).clone();
        let page_h = self.viewport.height;
        let trees = rustomium_layout::paginate(&tree, page_h, MAX_PRINT_PAGES);
        let count = trees.len();
        let targets = link_targets(dom, &trees, doc);
        let mut pages = Vec::with_capacity(count);
        for (i, page) in trees.iter().enumerate() {
            let content = self.paint_page(dom, document, page, settings.backgrounds);
            let (size, margins) = if i == 0 {
                (size, margins)
            } else {
                page_box(settings, &rules, i)
            };
            let mut list = DisplayList::new();
            if settings.backgrounds && !page.canvas_background.is_transparent() {
                // (The canvas colour fills the whole page box.)
                let c = page.canvas_background;
                let ch = |v: f32| (v.clamp(0.0, 1.0) * 255.0).round() as u8;
                list.fill_rect(
                    Rect::from_xywh(0.0, 0.0, size.0, size.1),
                    Color::rgba(ch(c.r), ch(c.g), ch(c.b), ch(c.a)),
                );
            }
            list.push_transform(Affine::translate(margins[3], margins[0]) * Affine::scale(scale));
            list.push_clip(Shape::Rect(Rect::from_xywh(
                0.0,
                0.0,
                self.viewport.width,
                self.viewport.height,
            )));
            list.append(&content);
            list.pop();
            list.pop();
            if let Some(date) = &settings.header_footer {
                let mut fonts = self.fonts.borrow_mut();
                header_footer(&mut list, &mut fonts, size, margins, date, doc, i, count);
            }
            let links = page_links(dom, page, &targets, doc, margins, scale);
            pages.push(PageOut { size, list, links });
        }
        // Back to the screen.
        rustomium_style::media::set_print_media(was_print);
        self.viewport = saved.0;
        self.scroll = saved.1;
        self.invalidate_style();
        let has_selection = crate::selection::current_selection(dom, document).is_some();
        let info = PrintInfo {
            pages: u32::try_from(count).unwrap_or(u32::MAX),
            title: doc.title.chars().take(1024).collect(),
            url: doc.url.href(),
            has_selection,
            page_size: asked,
        };
        (pages, info)
    }
}

/// Visits the box fragments of `tree` with their border boxes in page
/// area px (transforms are not applied).
fn walk_boxes(tree: &FragmentTree, mut f: impl FnMut(&rustomium_layout::BoxFragment, LRect)) {
    let mut stack: Vec<(&Fragment, (f32, f32))> =
        tree.root.children.iter().map(|c| (c, (0.0, 0.0))).collect();
    let mut seen = 0usize;
    while let Some((frag, origin)) = stack.pop() {
        seen += 1;
        if seen > 2_000_000 {
            break;
        }
        let r = frag.rect();
        let abs = LRect::new(origin.0 + r.x, origin.1 + r.y, r.width, r.height);
        match frag {
            Fragment::Box(b) => {
                f(b, abs);
                let o = (abs.x - b.scroll_offset.x, abs.y - b.scroll_offset.y);
                for c in b.children.iter() {
                    stack.push((c, o));
                }
            }
            Fragment::Line(l) => {
                for c in l.children.iter() {
                    stack.push((c, (abs.x, abs.y)));
                }
            }
            Fragment::Text(_) => {}
        }
    }
}

/// The URL a link element points to, if it is one.
fn link_url(dom: &Dom, node: NodeId, base: &Url) -> Option<Url> {
    if !(dom.is_html_element(node, "a") || dom.is_html_element(node, "area")) {
        return None;
    }
    let href = dom.get_attribute(node, "href")?;
    base.join(href.trim()).ok()
}

/// Where the in-document links of the printed pages go: (fragment, page,
/// y in page area px).
fn link_targets(
    dom: &Dom,
    pages: &[FragmentTree],
    doc: &PrintDocument<'_>,
) -> Vec<(String, u32, f32)> {
    let here = doc.url.without_fragment().href();
    let mut wanted: Vec<String> = Vec::new();
    for page in pages {
        walk_boxes(page, |b, _| {
            if let Some(node) = b.node
                && let Some(url) = link_url(dom, node, doc.base)
                && let Some(f) = url.fragment()
                && !f.is_empty()
                && url.without_fragment().href() == here
                && wanted.len() < 1000
                && !wanted.iter().any(|w| w == f)
            {
                wanted.push(f.to_owned());
            }
        });
    }
    let mut out: Vec<(String, u32, f32)> = Vec::new();
    if wanted.is_empty() {
        return out;
    }
    for (i, page) in pages.iter().enumerate() {
        walk_boxes(page, |b, abs| {
            let Some(node) = b.node else { return };
            let name = dom.get_attribute(node, "id").or_else(|| {
                dom.is_html_element(node, "a")
                    .then(|| dom.get_attribute(node, "name"))
                    .flatten()
            });
            if let Some(name) = name
                && wanted.iter().any(|w| w == name)
                && !out.iter().any(|(n, _, _)| n == name)
            {
                out.push((name.to_owned(), u32::try_from(i).unwrap_or(u32::MAX), abs.y));
            }
        });
    }
    out
}

/// The links on `page` in page px.
fn page_links(
    dom: &Dom,
    page: &FragmentTree,
    targets: &[(String, u32, f32)],
    doc: &PrintDocument<'_>,
    margins: [f32; 4],
    scale: f32,
) -> Vec<PrintLink> {
    let here = doc.url.without_fragment().href();
    let to_page = |r: LRect| {
        Rect::from_xywh(
            margins[3] + r.x * scale,
            margins[0] + r.y * scale,
            r.width * scale,
            r.height * scale,
        )
    };
    let mut out = Vec::new();
    walk_boxes(page, |b, abs| {
        if out.len() >= MAX_PAGE_LINKS || abs.width <= 0.0 || abs.height <= 0.0 {
            return;
        }
        let Some(node) = b.node else { return };
        let Some(url) = link_url(dom, node, doc.base) else {
            return;
        };
        let target = match url.fragment() {
            Some(f) if url.without_fragment().href() == here => {
                match targets.iter().find(|(n, _, _)| n == f) {
                    Some(&(_, page, y)) => PrintLinkTarget::Page(page, margins[0] + y * scale),
                    None => return,
                }
            }
            _ => {
                let href = url.href();
                if href.len() > MAX_LINK_URL
                    || !matches!(url.scheme(), "http" | "https" | "mailto" | "file")
                {
                    return;
                }
                PrintLinkTarget::Url(href)
            }
        };
        out.push(PrintLink {
            rect: to_page(abs),
            target,
        });
    });
    out
}

/// Paints the headers and footers of page `index` of `count` into its
/// margins, as Chrome lays them out: the date top left, the title top
/// centre, the URL bottom left, "n/N" bottom right.
#[allow(clippy::too_many_arguments)]
fn header_footer(
    list: &mut DisplayList,
    fonts: &mut rustomium_text::FontContext,
    size: (f32, f32),
    margins: [f32; 4],
    date: &str,
    doc: &PrintDocument<'_>,
    index: usize,
    count: usize,
) {
    const FONT: f32 = 10.7;
    let style = TextStyle::ui(FONT);
    let color = Color::rgba(0, 0, 0, 255);
    let side = DEFAULT_MARGIN.min(size.0 / 4.0);
    let width = (size.0 - 2.0 * side).max(0.0);
    let mut put = |text: &str, top: bool, align: f32| {
        if text.is_empty() {
            return;
        }
        let room = if top { margins[0] } else { margins[2] };
        if room < FONT * 1.5 {
            return;
        }
        // (Elided to the space available.)
        let mut t: String = text.chars().take(300).collect();
        let mut shaped = fonts.shape(&t, &style);
        while shaped.width > width * if align == 0.5 { 0.5 } else { 0.48 } && t.chars().count() > 2
        {
            let n = t.chars().count();
            t = t
                .chars()
                .take(n.saturating_sub(4).max(1))
                .collect::<String>()
                + "…";
            shaped = fonts.shape(&t, &style);
            if n <= 4 {
                break;
            }
        }
        let x = side + (width - shaped.width) * align;
        let y = if top {
            room / 2.0 + shaped.ascent / 2.0
        } else {
            size.1 - room / 2.0 + shaped.ascent / 2.0
        };
        list.text(&shaped, Point::new(x, y), color);
    };
    put(date, true, 0.0);
    put(doc.title, true, 0.5);
    put(&doc.url.href(), false, 0.0);
    put(&format!("{}/{}", index + 1, count), false, 1.0);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn page_boxes() {
        let s = PrintSettings::default();
        let (size, m) = page_box(&s, &[], 0);
        assert_eq!(size, A4);
        assert_eq!(m, [DEFAULT_MARGIN; 4]);
        let landscape = PrintSettings {
            landscape: Some(true),
            margins: PrintMargins::Custom([1.0, 2.0, 3.0, 4.0]),
            ..PrintSettings::default()
        };
        let (size, m) = page_box(&landscape, &[], 0);
        assert_eq!(size, (A4.1, A4.0));
        assert_eq!(m, [1.0, 2.0, 3.0, 4.0]);
        // Margins never leave less than 10px of page area.
        let wide = PrintSettings {
            margins: PrintMargins::Custom([1e4; 4]),
            ..PrintSettings::default()
        };
        let (size, m) = page_box(&wide, &[], 0);
        assert!(size.0 - m[1] - m[3] >= 9.9);
    }

    #[test]
    fn settings_are_sanitized() {
        let s = PrintSettings {
            paper: Some((f32::NAN, -5.0)),
            scale: 100.0,
            margins: PrintMargins::Custom([f32::INFINITY, -1.0, 2.0, 3.0]),
            ..PrintSettings::default()
        }
        .sanitized();
        assert_eq!(s.paper, Some((A4.0, 10.0)));
        assert_eq!(s.scale, 4.0);
        assert_eq!(s.margins, PrintMargins::Custom([0.0, 0.0, 2.0, 3.0]));
    }
}
