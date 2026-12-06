//! The built-in PDF viewer (FEA-010, docs/design-pdf.md), on `hayro`.
//!
//! PDFs are untrusted input and are only ever parsed here, in the renderer
//! process. A navigation response of type `application/pdf` becomes a
//! document whose body is buffered ([`crate::document::BodyKind::Pdf`]);
//! when it is complete, [`PdfFile::open`] parses it and [`viewer_html`]
//! builds a static viewer page: one `<canvas data-pdf-page>` box per page
//! (sized in CSS px from the page's dimensions, times the zoom custom
//! property `--z` on the root) and a transparent text layer over it, so
//! find-in-page, selection and copy work as on any page.
//!
//! Paint asks [`PdfView::page_content`] for each page box: pages near the
//! viewport are recorded as vectors (`hayro-interpret` driving our display
//! list device, [`crate::pdf_vector`]) and cached (bounded); a page too
//! large for that is drawn into an image at the device scale by our CPU
//! renderer. The others draw a white placeholder until scrolling brings
//! them close ([`PdfView::needs_render`] then asks for a repaint).

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet, VecDeque};
use std::fmt::Write as _;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::rc::Rc;
use std::sync::Arc;

use hayro_interpret::TransformExt;
use hayro_interpret::font::GlyphRun;
use hayro_interpret::hayro_cmap::BfString;
use hayro_interpret::hayro_syntax::{LoadPdfError, Pdf};
use hayro_interpret::kurbo::{BezPath, Point, Rect as KRect};
use hayro_interpret::{
    BlendMode, ClipPath, Context, Device, DrawMode, DrawProps, Image as PdfImage, ImageDrawProps,
    InterpreterCache, InterpreterSettings, SoftMask, interpret_page,
};
use rustomium_gfx::{
    Brush, Color, DisplayItem, DisplayList, FillRule, Image, Rect, RgbaImage, Shape,
};
use rustomium_text::{FontContext, FontFamily, TextStyle};

use crate::pages::escape;

/// Largest PDF body the viewer accepts (bytes); larger files get an error
/// page (they can still be downloaded).
pub const MAX_PDF_BYTES: usize = 256 * 1024 * 1024;
/// Most pages shown.
pub const MAX_PAGES: usize = 10_000;
/// Pages whose text is extracted for the text layer.
const MAX_TEXT_PAGES: usize = 500;
/// Characters of text layer over all pages.
const MAX_TEXT_CHARS: usize = 2_000_000;
/// Largest raster of one page (pixels); larger pages render at a lower
/// scale and are upscaled.
const MAX_RASTER_PIXELS: u64 = 16 * 1024 * 1024;
/// Most display items of a page drawn as a raster (a page too large to
/// keep as vectors); what such a page draws after them is left out.
const MAX_RASTER_ITEMS: usize = 2_000_000;
/// Pixels of page rasters kept per document.
const MAX_CACHE_PIXELS: u64 = 48 * 1024 * 1024;
/// Largest scale (device px per point) pages are recorded at as vectors.
const MAX_VECTOR_SCALE: f32 = 16.0;
/// Bytes of vector recordings kept per document.
const MAX_VECTOR_BYTES: usize = 192 * 1024 * 1024;
/// Decoded images kept for vector recordings, at most.
const MAX_CACHED_IMAGES: usize = 256;

/// Whether pages are drawn as vectors (`RUSTOMIUM_PDF_VECTOR=0` rasterizes
/// every page instead: the recording drawn by our CPU renderer).
pub fn vector_enabled() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var("RUSTOMIUM_PDF_VECTOR").map_or(true, |v| v != "0"))
}

/// CSS px per PDF point.
pub const PX_PER_PT: f32 = 4.0 / 3.0;
/// Gap between pages and around them (CSS px).
pub const PAGE_GAP: f32 = 12.0;
/// Zoom range of the viewer.
pub const MIN_ZOOM: f32 = 0.25;
/// Largest zoom.
pub const MAX_ZOOM: f32 = 5.0;

/// Whether a response's MIME type essence (lowercase) is shown by the PDF
/// viewer.
pub fn is_pdf_mime(essence: &str) -> bool {
    essence.eq_ignore_ascii_case("application/pdf")
        || essence.eq_ignore_ascii_case("application/x-pdf")
}

/// Why a PDF could not be shown.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PdfError {
    /// Larger than [`MAX_PDF_BYTES`].
    TooLarge,
    /// Needs a password to open.
    PasswordProtected,
    /// Encrypted with a method hayro does not support, or broken
    /// encryption data.
    UnsupportedEncryption,
    /// Not a PDF, or damaged beyond repair (no pages).
    Invalid,
}

impl PdfError {
    /// The heading and explanation of the error page.
    pub fn message(self) -> (&'static str, &'static str) {
        match self {
            PdfError::TooLarge => (
                "This PDF is too large",
                "PDF files larger than 256 MB are not shown. Download the file to open it with another application.",
            ),
            PdfError::PasswordProtected => (
                "This PDF is password-protected",
                "Opening password-protected PDFs is not supported yet. Download the file to open it with another application.",
            ),
            PdfError::UnsupportedEncryption => (
                "This PDF can\u{2019}t be decrypted",
                "The file uses an encryption method that is not supported.",
            ),
            PdfError::Invalid => (
                "This PDF can\u{2019}t be opened",
                "The file is damaged or is not a PDF document.",
            ),
        }
    }
}

/// A parsed PDF file.
pub struct PdfFile {
    pdf: Pdf,
    /// Page sizes in points (rotation applied).
    sizes: Vec<(f32, f32)>,
    title: Option<String>,
}

impl std::fmt::Debug for PdfFile {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PdfFile")
            .field("pages", &self.sizes.len())
            .finish_non_exhaustive()
    }
}

impl PdfFile {
    /// Parses `bytes` (with the empty password, as viewers do for files
    /// that are only owner-protected).
    pub fn open(bytes: Vec<u8>) -> Result<PdfFile, PdfError> {
        if bytes.len() > MAX_PDF_BYTES {
            return Err(PdfError::TooLarge);
        }
        let parsed = catch_unwind(AssertUnwindSafe(|| {
            let pdf = Pdf::new(bytes)?;
            let sizes: Vec<(f32, f32)> = pdf
                .pages()
                .iter()
                .take(MAX_PAGES)
                .map(|p| {
                    let (w, h) = p.render_dimensions();
                    let ok = |v: f32| {
                        if v.is_finite() && v >= 1.0 {
                            v.min(14_400.0)
                        } else {
                            612.0
                        }
                    };
                    (ok(w), ok(h))
                })
                .collect();
            let title = pdf
                .metadata()
                .title
                .as_deref()
                .map(decode_text_string)
                .map(|t| t.trim().to_owned())
                .filter(|t| !t.is_empty());
            Ok::<_, LoadPdfError>(PdfFile { pdf, sizes, title })
        }));
        match parsed {
            Ok(Ok(file)) if !file.sizes.is_empty() => Ok(file),
            Ok(Ok(_)) => Err(PdfError::Invalid),
            Ok(Err(LoadPdfError::Decryption(e))) => Err(classify_decryption(e)),
            Ok(Err(LoadPdfError::Invalid)) | Err(_) => Err(PdfError::Invalid),
        }
    }

    /// Number of pages shown.
    pub fn page_count(&self) -> usize {
        self.sizes.len()
    }

    /// Size of page `i` in points.
    pub fn page_size(&self, i: usize) -> Option<(f32, f32)> {
        self.sizes.get(i).copied()
    }

    /// The document title from its metadata, if any.
    pub fn title(&self) -> Option<&str> {
        self.title.as_deref()
    }

    /// Renders page `i` at `scale` device pixels per point over white:
    /// its recording (cut short past [`MAX_RASTER_ITEMS`]) drawn by our
    /// CPU renderer (`None`: no such page, or hayro panicked).
    pub fn render_page(&self, i: usize, scale: f32) -> Option<RgbaImage> {
        let page = self.pdf.pages().get(i)?;
        let (w, h) = self.page_size(i)?;
        let mut scale = scale.max(0.01);
        let px = |s: f32| (u64::from((w * s).ceil() as u32)) * u64::from((h * s).ceil() as u32);
        if px(scale) > MAX_RASTER_PIXELS {
            scale *= (MAX_RASTER_PIXELS as f32 / px(scale) as f32).sqrt();
        }
        // The CPU renderer's targets are at most u16::MAX on a side.
        scale = scale.min(65_000.0 / w.max(h));
        let (width, height) = (
            ((w * scale).ceil() as u32).max(1),
            ((h * scale).ceil() as u32).max(1),
        );
        let (rec, complete) = crate::pdf_vector::record_prefix(
            page,
            (w, h),
            scale,
            &mut crate::pdf_vector::ImageCache::new(),
            MAX_RASTER_ITEMS,
        )
        .ok()?;
        if !complete && std::env::var_os("RUSTOMIUM_PDF_TRACE").is_some() {
            eprintln!(
                "rustomium-renderer: PDF page {} cut short at {MAX_RASTER_ITEMS} items",
                i + 1
            );
        }
        catch_unwind(AssertUnwindSafe(|| {
            rustomium_gfx::CpuRenderer::new().render(&rec.list, width, height, 1.0, Color::WHITE)
        }))
        .ok()
    }

    /// Records page `i` as vectors at `scale` device pixels per point
    /// (see [`crate::pdf_vector`]); `Err` when the recording is too large
    /// (the page is rasterized instead) or hayro panicked.
    pub fn record_page(
        &self,
        i: usize,
        scale: f32,
        images: &mut crate::pdf_vector::ImageCache,
    ) -> Result<crate::pdf_vector::VectorPage, crate::pdf_vector::Unsupported> {
        self.record_page_limited(i, scale, images, crate::pdf_vector::MAX_ITEMS)
    }

    /// [`PdfFile::record_page`] in at most `max_items` display items.
    pub fn record_page_limited(
        &self,
        i: usize,
        scale: f32,
        images: &mut crate::pdf_vector::ImageCache,
        max_items: usize,
    ) -> Result<crate::pdf_vector::VectorPage, crate::pdf_vector::Unsupported> {
        let page = self
            .pdf
            .pages()
            .get(i)
            .ok_or(crate::pdf_vector::Unsupported::Panic)?;
        let size = self
            .page_size(i)
            .ok_or(crate::pdf_vector::Unsupported::Panic)?;
        let mut scale = scale.max(0.01);
        // (Hairline widths and sampled shadings are set by the scale; very
        // large scales gain nothing.)
        scale = scale.min(MAX_VECTOR_SCALE);
        crate::pdf_vector::record(page, size, scale, images, max_items)
    }

    /// The text of page `i` as positioned runs (page points, origin top
    /// left).
    pub fn page_text(&self, i: usize) -> Vec<TextRun> {
        let Some(page) = self.pdf.pages().get(i) else {
            return Vec::new();
        };
        let Some((w, h)) = self.page_size(i) else {
            return Vec::new();
        };
        catch_unwind(AssertUnwindSafe(|| {
            let cache = InterpreterCache::new();
            let settings = InterpreterSettings::default();
            let mut context = Context::new(
                page.initial_transform(true).to_kurbo(),
                KRect::new(0.0, 0.0, f64::from(w), f64::from(h)),
                &cache,
                page.xref(),
                settings,
            );
            let mut extractor = TextExtractor::default();
            interpret_page(page, &mut context, &mut extractor);
            extractor.finish()
        }))
        .unwrap_or_default()
    }
}

fn classify_decryption(e: hayro_interpret::hayro_syntax::DecryptionError) -> PdfError {
    use hayro_interpret::hayro_syntax::DecryptionError as D;
    match e {
        D::PasswordProtected => PdfError::PasswordProtected,
        D::MissingIDEntry | D::InvalidEncryption | D::UnsupportedAlgorithm => {
            PdfError::UnsupportedEncryption
        }
    }
}

/// A PDF text string: UTF-16BE with a BOM, UTF-8 with a BOM, else
/// PDFDocEncoding (taken as Latin-1, which matches it for printable text).
fn decode_text_string(bytes: &[u8]) -> String {
    if let Some(rest) = bytes.strip_prefix(&[0xFE, 0xFF]) {
        let units: Vec<u16> = rest
            .as_chunks::<2>()
            .0
            .iter()
            .map(|&c| u16::from_be_bytes(c))
            .collect();
        return String::from_utf16_lossy(&units);
    }
    if let Some(rest) = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]) {
        return String::from_utf8_lossy(rest).into_owned();
    }
    bytes.iter().map(|&b| char::from(b)).collect()
}

/// A run of text on one baseline, in page points (origin top left).
#[derive(Debug, Clone, PartialEq)]
pub struct TextRun {
    /// The text.
    pub text: String,
    /// Left end of the baseline.
    pub x: f32,
    /// The baseline.
    pub y: f32,
    /// Width of the run.
    pub width: f32,
    /// Font size.
    pub size: f32,
}

/// Collects the glyphs with Unicode values into [`TextRun`]s.
#[derive(Default)]
struct TextExtractor {
    runs: Vec<TextRun>,
    /// End x of the last glyph of the current run (estimated).
    end: f32,
    chars: usize,
}

impl TextExtractor {
    const MAX_CHARS: usize = 200_000;

    fn push_glyph(&mut self, text: &str, origin: Point, size: f32, advance: f32) {
        if self.chars >= Self::MAX_CHARS || !(size.is_finite() && size > 0.5) {
            return;
        }
        let (x, y) = (origin.x as f32, origin.y as f32);
        if !(x.is_finite() && y.is_finite()) {
            return;
        }
        self.chars += text.chars().count();
        if let Some(last) = self.runs.last_mut() {
            let same_line =
                (last.y - y).abs() < size * 0.25 && (last.size - size).abs() < size * 0.2;
            let gap = x - self.end;
            if same_line && gap > -size * 0.6 && gap < size * 1.5 {
                if gap > size * 0.2 && !last.text.ends_with(' ') && !text.starts_with(' ') {
                    last.text.push(' ');
                }
                last.text.push_str(text);
                self.end = self.end.max(x + advance);
                last.width = self.end - last.x;
                return;
            }
        }
        self.runs.push(TextRun {
            text: text.to_owned(),
            x,
            y,
            width: advance,
            size,
        });
        self.end = x + advance;
    }

    fn finish(mut self) -> Vec<TextRun> {
        self.runs.retain(|r| !r.text.trim().is_empty());
        for r in &mut self.runs {
            let t = r.text.trim_end().len();
            r.text.truncate(t);
        }
        self.runs
    }
}

impl<'a> Device<'a> for TextExtractor {
    fn draw_path(&mut self, _: &BezPath, _: DrawProps<'a>, _: &DrawMode) {}
    fn push_clip_path(&mut self, _: &ClipPath) {}
    fn push_transparency_group(&mut self, _: f32, _: Option<SoftMask<'a>>, _: BlendMode) {}
    fn draw_glyph_run(&mut self, run: &GlyphRun<'_, 'a>, props: DrawProps<'a>, _: &DrawMode) {
        let glyphs = run.glyphs();
        for (i, glyph) in glyphs.iter().enumerate() {
            let Some(u) = glyph.as_unicode() else {
                continue;
            };
            let t = props.transform * glyph.transform();
            let origin = t * Point::ZERO;
            // Glyph space has 1000 units per em: the transformed em
            // height is the font size on the page.
            let size = (t * Point::new(0.0, 1000.0) - origin).hypot() as f32;
            let advance = match glyphs.get(i + 1) {
                Some(next) => {
                    let n = (props.transform * next.transform()) * Point::ZERO;
                    ((n.x - origin.x) as f32).clamp(0.0, size * 2.0)
                }
                None => size * 0.5,
            };
            let text = match u {
                BfString::Char(c) => c.to_string(),
                BfString::String(s) => s,
            };
            let text: String = text.chars().filter(|c| !c.is_control()).collect();
            if !text.is_empty() {
                self.push_glyph(&text, origin, size, advance);
            }
        }
    }
    fn draw_image(&mut self, _: PdfImage<'a, '_>, _: ImageDrawProps<'a>) {}
    fn pop_clip(&mut self) {}
    fn pop_transparency_group(&mut self) {}
}

/// The name shown for the document: its title, else the file name.
pub fn display_name(file: &PdfFile, url: &str) -> String {
    if let Some(t) = file.title() {
        return t.to_owned();
    }
    let path = url.split(['?', '#']).next().unwrap_or(url);
    let name = path.rsplit('/').next().unwrap_or(path);
    let name = rustomium_url::percent::percent_decode_str(name);
    if name.is_empty() {
        url.to_owned()
    } else {
        name
    }
}

/// Height of the toolbar of a viewer shown inside a frame (CSS px).
pub const TOOLBAR_HEIGHT: f32 = 32.0;

/// A toolbar icon (16 × 16, white strokes).
fn icon(path: &str) -> String {
    format!(
        "<svg width=16 height=16 viewBox=\"0 0 16 16\"><path d=\"{path}\" fill=none stroke=#fff stroke-width=1.6 stroke-linecap=round stroke-linejoin=round /></svg>"
    )
}

/// The toolbar of a viewer inside a frame (`<embed>`, `<object>`,
/// `<iframe>`): the browser's PDF toolbar belongs to the tab's top-level
/// document, so a framed viewer carries its own. Its buttons are elements
/// with `data-pdf-cmd` that the renderer handles on click
/// (`renderer/pdf_viewer.rs`); the page number and zoom labels
/// (`#pdf-page`, `#pdf-zoom`) are updated by the renderer.
fn toolbar_html(out: &mut String, file: &PdfFile, url: &str) {
    let button = |cmd: &str, label: &str, body: &str| {
        format!(
            "<span class=bt role=button data-pdf-cmd={cmd} title=\"{label}\" aria-label=\"{label}\">{body}</span>"
        )
    };
    let _ = write!(
        out,
        "<div class=tb id=pdf-toolbar><span class=tt>{title}</span>{prev}{next}\
         <span class=pn><span id=pdf-page>1</span> / {pages}</span><span class=sp></span>\
         {out_}<span class=zl id=pdf-zoom>100%</span>{in_}{fit}<span class=sp></span>{download}</div>",
        title = escape(&display_name(file, url)),
        prev = button("prev", "Previous page", &icon("M10 3 5 8l5 5")),
        next = button("next", "Next page", &icon("M6 3l5 5-5 5")),
        pages = file.page_count(),
        out_ = button("zoom-out", "Zoom out", &icon("M3 8h10")),
        in_ = button("zoom-in", "Zoom in", &icon("M3 8h10M8 3v10")),
        fit = button(
            "fit",
            "Fit to width",
            &icon("M2 8h12M5 5 2 8l3 3M11 5l3 3-3 3")
        ),
        download = button(
            "download",
            "Download",
            &icon("M8 2v8M4.5 6.5 8 10l3.5-3.5M3 13.5h10")
        ),
    );
}

/// The viewer page for `file` (static HTML, no script). The text layer
/// spans are scaled horizontally to the width the PDF gives their text,
/// measured with `fonts`. With `embed` (a viewer inside a frame), the page
/// carries its own toolbar and the token `embed` as `data-pdf-viewer` on
/// its root (see [`PdfFrames`]).
pub fn viewer_html(
    file: &PdfFile,
    url: &str,
    fonts: &mut FontContext,
    embed: Option<&str>,
) -> String {
    let mut out = String::with_capacity(4096 + file.page_count() * 256);
    let top = if embed.is_some() { TOOLBAR_HEIGHT } else { 0.0 };
    let _ = write!(
        out,
        "<!DOCTYPE html><html style=\"--z:1\"{}><head><meta charset=utf-8><title>{}</title><style>\
         html{{background:#525659;color-scheme:light}}\
         body{{margin:0;padding:{pad}px 0 0}}\
         .pg{{position:relative;margin:0 auto {gap}px;background:#fff;box-shadow:0 1px 4px rgba(0,0,0,.45)}}\
         .pg>canvas{{display:block;width:100%;height:100%}}\
         .tl{{position:absolute;left:0;top:0;right:0;bottom:0;overflow:hidden;color:transparent;line-height:1;font-family:sans-serif}}\
         .tl>span{{position:absolute;white-space:pre;transform-origin:0 0}}\
         ::selection{{background:rgba(0,100,255,.3)}}\
         .tb{{position:fixed;left:0;top:0;right:0;height:{top}px;z-index:1;display:flex;align-items:center;gap:2px;padding:0 6px;box-sizing:border-box;background:#323639;color:#f1f1f1;font:13px sans-serif;white-space:nowrap;overflow:hidden;box-shadow:0 1px 3px rgba(0,0,0,.4);user-select:none}}\
         .tt{{flex:1 1 auto;min-width:0;overflow:hidden;text-overflow:ellipsis;padding-right:6px}}\
         .bt{{display:flex;align-items:center;justify-content:center;flex:none;width:26px;height:26px;border-radius:13px;cursor:pointer}}\
         .bt:hover{{background:rgba(255,255,255,.14)}}\
         .pn{{flex:none;padding:0 4px}}\
         .zl{{flex:none;min-width:40px;text-align:center}}\
         .sp{{flex:none;width:1px;height:18px;margin:0 6px;background:rgba(255,255,255,.25)}}\
         </style></head><body>",
        embed
            .map(|t| format!(" data-pdf-viewer=\"{}\"", escape(t)))
            .unwrap_or_default(),
        escape(&display_name(file, url)),
        gap = PAGE_GAP,
        pad = top + PAGE_GAP,
    );
    if embed.is_some() {
        toolbar_html(&mut out, file, url);
    }
    let mut text_chars = 0usize;
    let style = |size: f32| TextStyle {
        families: vec![FontFamily::SansSerif],
        size,
        ..TextStyle::default()
    };
    let measure_style = style(100.0);
    for (i, &(w, h)) in file.sizes.iter().enumerate() {
        let (cw, ch) = (w * PX_PER_PT, h * PX_PER_PT);
        let _ = write!(
            out,
            "<div class=pg id=page{} style=\"width:calc(var(--z)*{cw:.2}px);height:calc(var(--z)*{ch:.2}px)\">\
             <canvas data-pdf-page={i}></canvas>",
            i + 1
        );
        if i < MAX_TEXT_PAGES && text_chars < MAX_TEXT_CHARS {
            let runs = file.page_text(i);
            if !runs.is_empty() {
                out.push_str("<div class=tl>");
                for r in runs {
                    text_chars += r.text.len();
                    let measured = fonts.shape(&r.text, &measure_style).width / 100.0;
                    let k = if measured > 0.0 && r.width > 0.0 {
                        (r.width / (measured * r.size)).clamp(0.05, 20.0)
                    } else {
                        1.0
                    };
                    // The span's top is the baseline less the ascent
                    // (≈ 0.8 em with `line-height: 1`).
                    let top = r.y - r.size * 0.8;
                    let _ = write!(
                        out,
                        "<span style=\"left:{:.3}%;top:{:.3}%;font-size:calc(var(--z)*{:.2}px);transform:scaleX({k:.4})\">{}</span>",
                        r.x / w * 100.0,
                        top / h * 100.0,
                        r.size * PX_PER_PT,
                        escape(&r.text)
                    );
                }
                out.push_str("</div>");
            }
        }
        out.push_str("</div>");
    }
    out.push_str("</body></html>");
    out
}

/// The page index of a viewer page box (`<canvas data-pdf-page>`).
pub fn page_of(dom: &rustomium_dom::Dom, node: rustomium_dom::NodeId) -> Option<usize> {
    let e = dom.element(node)?;
    if &*e.local_name != "canvas" {
        return None;
    }
    e.attribute("data-pdf-page")?.parse().ok()
}

/// A rasterized page.
struct Raster {
    /// Device pixels per point it was rendered at.
    scale: f32,
    /// The image in point units.
    image: Image,
    /// The last box it was drawn into, and the list for it (the same list
    /// for the same box: the paint cache compares pointers).
    wrapped: Option<(u32, u32, Arc<DisplayList>)>,
    pixels: u64,
}

impl Raster {
    fn list(&mut self, width: f32, height: f32) -> Arc<DisplayList> {
        let key = (width.to_bits(), height.to_bits());
        if let Some((w, h, l)) = &self.wrapped
            && (*w, *h) == key
        {
            return l.clone();
        }
        let mut l = DisplayList::new();
        l.push(DisplayItem::Image {
            image: self.image.clone(),
            dest: Rect::new(0.0, 0.0, width, height),
        });
        let l = Arc::new(l);
        self.wrapped = Some((key.0, key.1, l.clone()));
        l
    }
}

/// A page recorded as vectors, and the list last wrapped for a box.
struct Vector {
    page: crate::pdf_vector::VectorPage,
    wrapped: Option<(u32, u32, Arc<DisplayList>)>,
}

impl Vector {
    fn list(&mut self, width: f32, height: f32, page_width: f32) -> Arc<DisplayList> {
        let key = (width.to_bits(), height.to_bits());
        if let Some((w, h, l)) = &self.wrapped
            && (*w, *h) == key
        {
            return l.clone();
        }
        let mut l = DisplayList::new();
        // Recorded device pixels to the box's CSS px.
        l.push_transform(rustomium_gfx::Affine::scale(
            width / (page_width * self.page.scale),
        ));
        l.push_list(self.page.list.clone());
        l.pop();
        let l = Arc::new(l);
        self.wrapped = Some((key.0, key.1, l.clone()));
        l
    }
}

/// Whether a recording at `have` device px per point serves `want`.
fn vector_serves(have: f32, want: f32) -> bool {
    let want = want.min(MAX_VECTOR_SCALE);
    have >= want * 0.5 && have <= want * 2.0
}

/// The viewer state of a PDF document, kept by its engine.
pub struct PdfView {
    file: PdfFile,
    /// Pages recorded as vectors.
    vectors: RefCell<HashMap<usize, Vector>>,
    vector_order: RefCell<VecDeque<usize>>,
    /// Pages that cannot be recorded as vectors (rasterized).
    raster_only: RefCell<HashSet<usize>>,
    images: RefCell<crate::pdf_vector::ImageCache>,
    /// Pages are drawn as vectors where they can be ([`vector_enabled`]).
    vector: Cell<bool>,
    /// Most display items of a page's recording.
    max_items: Cell<usize>,
    rasters: RefCell<HashMap<usize, Raster>>,
    order: RefCell<VecDeque<usize>>,
    /// Pages within reach of the viewport (set before each paint).
    near: RefCell<HashSet<usize>>,
    /// White page placeholders by size bits.
    blank: RefCell<HashMap<(u32, u32), Arc<DisplayList>>>,
    /// The zoom (`--z`).
    zoom: Cell<f32>,
    /// The token on the root of a viewer inside a frame (its page has a
    /// toolbar of [`TOOLBAR_HEIGHT`] above the pages).
    token: Option<String>,
    /// The page and zoom the in-frame toolbar shows.
    shown: Cell<(usize, f32)>,
}

impl std::fmt::Debug for PdfView {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PdfView")
            .field("file", &self.file)
            .finish_non_exhaustive()
    }
}

impl PdfView {
    /// The view of `file`.
    pub fn new(file: PdfFile) -> PdfView {
        PdfView {
            file,
            vectors: RefCell::default(),
            vector_order: RefCell::default(),
            raster_only: RefCell::default(),
            images: RefCell::default(),
            vector: Cell::new(vector_enabled()),
            max_items: Cell::new(crate::pdf_vector::MAX_ITEMS),
            rasters: RefCell::default(),
            order: RefCell::default(),
            near: RefCell::default(),
            blank: RefCell::default(),
            zoom: Cell::new(1.0),
            token: None,
            shown: Cell::new((1, 1.0)),
        }
    }

    /// The view of `file` shown inside a frame, whose viewer page (built
    /// with `viewer_html(.., Some(token))`) has its own toolbar.
    pub fn embedded(file: PdfFile, token: String) -> PdfView {
        PdfView {
            token: Some(token),
            ..PdfView::new(file)
        }
    }

    /// The token of a viewer inside a frame.
    pub fn token(&self) -> Option<&str> {
        self.token.as_deref()
    }

    /// Height of the viewer's own toolbar (0 for the tab's viewer).
    pub fn toolbar_height(&self) -> f32 {
        if self.token.is_some() {
            TOOLBAR_HEIGHT
        } else {
            0.0
        }
    }

    /// Records that the toolbar shows `page` and `zoom`; returns whether
    /// that changed.
    pub fn set_shown(&self, page: usize, zoom: f32) -> bool {
        self.shown.replace((page, zoom)) != (page, zoom)
    }

    /// The scroll offset that shows page `i` (0-based) at the top of the
    /// view, below the toolbar.
    pub fn page_scroll(&self, i: usize) -> f32 {
        self.page_top(i) - PAGE_GAP - self.toolbar_height()
    }

    /// Height of the viewer document in CSS px at the current zoom.
    pub fn document_height(&self) -> f32 {
        self.page_top(self.file.sizes.len())
    }

    /// The file.
    pub fn file(&self) -> &PdfFile {
        &self.file
    }

    /// The zoom.
    pub fn zoom(&self) -> f32 {
        self.zoom.get()
    }

    /// Sets the zoom (clamped); returns the value set.
    pub fn set_zoom(&self, zoom: f32) -> f32 {
        let z = if zoom.is_finite() {
            zoom.clamp(MIN_ZOOM, MAX_ZOOM)
        } else {
            1.0
        };
        self.zoom.set(z);
        z
    }

    /// Sets the pages near the viewport (rendered at the next paint).
    pub fn set_near(&self, pages: HashSet<usize>) {
        *self.near.borrow_mut() = pages;
    }

    /// Whether one of `pages` has no raster for the current zoom at
    /// `scale` device pixels per CSS px (a paint would render it).
    pub fn needs_render(&self, pages: &HashSet<usize>, scale: f32) -> bool {
        let rasters = self.rasters.borrow();
        let vectors = self.vectors.borrow();
        let want = self.zoom.get() * PX_PER_PT * scale;
        pages.iter().any(|p| match rasters.get(p) {
            _ if vectors
                .get(p)
                .is_some_and(|v| vector_serves(v.page.scale, want)) =>
            {
                false
            }
            Some(r) => !same_scale(r.scale, want, self.file.page_size(*p)),
            None => *p < self.file.page_count(),
        })
    }

    /// Top of page `i`'s box in document CSS px at the current zoom (the
    /// viewer stacks the pages with [`PAGE_GAP`] above each).
    pub fn page_top(&self, i: usize) -> f32 {
        let z = self.zoom.get();
        self.file.sizes[..i.min(self.file.sizes.len())]
            .iter()
            .map(|&(_, h)| h * PX_PER_PT * z + PAGE_GAP)
            .sum::<f32>()
            + PAGE_GAP
            + self.toolbar_height()
    }

    /// The pages whose boxes come within one viewport height of the
    /// visible area (`scroll_y`, `height` in CSS px).
    pub fn pages_near(&self, scroll_y: f32, height: f32) -> HashSet<usize> {
        let (lo, hi) = (scroll_y - height, scroll_y + 2.0 * height);
        let z = self.zoom.get();
        let mut out = HashSet::new();
        let mut top = PAGE_GAP + self.toolbar_height();
        for (i, &(_, h)) in self.file.sizes.iter().enumerate() {
            let bottom = top + h * PX_PER_PT * z;
            if bottom >= lo && top <= hi {
                out.insert(i);
            }
            if top > hi {
                break;
            }
            top = bottom + PAGE_GAP;
        }
        out
    }

    /// The current page (1-based): the one at a third of the viewport's
    /// height, or the last one above it.
    pub fn current_page(&self, scroll_y: f32, height: f32) -> usize {
        let bar = self.toolbar_height();
        let probe = scroll_y + bar + (height - bar).max(0.0) / 3.0;
        let z = self.zoom.get();
        let mut top = PAGE_GAP + bar;
        for (i, &(_, h)) in self.file.sizes.iter().enumerate() {
            let bottom = top + h * PX_PER_PT * z;
            if probe < bottom + PAGE_GAP {
                return i + 1;
            }
            top = bottom + PAGE_GAP;
        }
        self.file.sizes.len()
    }

    /// The zoom at which the widest page fills `width` CSS px (less the
    /// margins).
    pub fn fit_width_zoom(&self, width: f32) -> f32 {
        let widest = self
            .file
            .sizes
            .iter()
            .map(|&(w, _)| w)
            .fold(0.0_f32, f32::max);
        if widest <= 0.0 {
            return 1.0;
        }
        ((width - 2.0 * PAGE_GAP - 8.0) / (widest * PX_PER_PT)).clamp(MIN_ZOOM, MAX_ZOOM)
    }

    /// Number of page rasters held.
    pub fn rasters_held(&self) -> usize {
        self.rasters.borrow().len()
    }

    /// What the box of page `page` (`width` × `height` CSS px) draws at
    /// `scale` device pixels per CSS px: its raster when it is near the
    /// viewport (rendered now if needed), else what is cached or a white
    /// placeholder.
    pub fn page_content(
        &self,
        page: usize,
        width: f32,
        height: f32,
        scale: f32,
    ) -> Option<Arc<DisplayList>> {
        let (w, _) = self.file.page_size(page)?;
        if !(width > 0.0 && height > 0.0) {
            return None;
        }
        // Device pixels per point for this box.
        let want = width / w * scale;
        let near = self.near.borrow().contains(&page);
        if self.vector.get()
            && !self.raster_only.borrow().contains(&page)
            && let Some(list) = self.vector_content(page, width, height, want, near)
        {
            return Some(list);
        }
        {
            let mut rasters = self.rasters.borrow_mut();
            if let Some(r) = rasters.get_mut(&page)
                && (!near || same_scale(r.scale, want, self.file.page_size(page)))
            {
                return Some(r.list(width, height));
            }
        }
        if !near {
            return Some(self.blank(width, height));
        }
        let Some(raster) = self.file.render_page(page, want) else {
            return Some(self.blank(width, height));
        };
        let pixels = u64::from(raster.width) * u64::from(raster.height);
        let mut r = Raster {
            scale: want,
            image: Image::from_rgba(raster),
            wrapped: None,
            pixels,
        };
        let list = r.list(width, height);
        self.insert(page, r);
        Some(list)
    }

    /// The page as vectors: a recording that serves `want` (recorded now
    /// when the page is near), or any recording while the page is not
    /// near. `None`: rasterize (the page cannot be recorded) or nothing
    /// recorded yet.
    fn vector_content(
        &self,
        page: usize,
        width: f32,
        height: f32,
        want: f32,
        near: bool,
    ) -> Option<Arc<DisplayList>> {
        let (w, _) = self.file.page_size(page)?;
        {
            let mut vectors = self.vectors.borrow_mut();
            if let Some(v) = vectors.get_mut(&page)
                && (!near || vector_serves(v.page.scale, want))
            {
                return Some(v.list(width, height, w));
            }
        }
        if !near {
            return None;
        }
        let recorded = {
            let mut images = self.images.borrow_mut();
            if images.len() > MAX_CACHED_IMAGES {
                images.clear();
            }
            self.file
                .record_page_limited(page, want, &mut images, self.max_items.get())
        };
        match recorded {
            Ok(rec) => {
                let mut v = Vector {
                    page: rec,
                    wrapped: None,
                };
                let list = v.list(width, height, w);
                self.insert_vector(page, v);
                Some(list)
            }
            Err(why) => {
                if std::env::var_os("RUSTOMIUM_PDF_TRACE").is_some() {
                    eprintln!(
                        "rustomium-renderer: PDF page {} drawn as a raster: {why:?}",
                        page + 1
                    );
                }
                self.raster_only.borrow_mut().insert(page);
                None
            }
        }
    }

    fn insert_vector(&self, page: usize, v: Vector) {
        let mut vectors = self.vectors.borrow_mut();
        let mut order = self.vector_order.borrow_mut();
        vectors.insert(page, v);
        order.retain(|&p| p != page);
        order.push_back(page);
        let near = self.near.borrow();
        let mut total: usize = vectors.values().map(|v| v.page.bytes).sum();
        let mut i = 0;
        while total > MAX_VECTOR_BYTES && i < order.len() {
            let p = order[i];
            if p == page || near.contains(&p) {
                i += 1;
                continue;
            }
            order.remove(i);
            if let Some(v) = vectors.remove(&p) {
                total -= v.page.bytes;
            }
        }
    }

    /// Draws pages as vectors (where they can be) or always rasterizes.
    pub fn set_vector(&self, on: bool) {
        self.vector.set(on);
    }

    /// Sets the most display items of a page's recording (tests).
    #[cfg(test)]
    pub(crate) fn set_max_items(&self, n: usize) {
        self.max_items.set(n);
    }

    /// Number of pages held as vector recordings.
    pub fn vectors_held(&self) -> usize {
        self.vectors.borrow().len()
    }

    fn insert(&self, page: usize, raster: Raster) {
        let mut rasters = self.rasters.borrow_mut();
        let mut order = self.order.borrow_mut();
        rasters.insert(page, raster);
        order.retain(|&p| p != page);
        order.push_back(page);
        let near = self.near.borrow();
        let mut total: u64 = rasters.values().map(|r| r.pixels).sum();
        let mut i = 0;
        while total > MAX_CACHE_PIXELS && i < order.len() {
            let p = order[i];
            if p == page || near.contains(&p) {
                i += 1;
                continue;
            }
            order.remove(i);
            if let Some(r) = rasters.remove(&p) {
                total -= r.pixels;
            }
        }
    }

    fn blank(&self, width: f32, height: f32) -> Arc<DisplayList> {
        let key = (width.to_bits(), height.to_bits());
        let mut blank = self.blank.borrow_mut();
        if blank.len() > 64 {
            blank.clear();
        }
        blank
            .entry(key)
            .or_insert_with(|| {
                let mut l = DisplayList::new();
                l.push(DisplayItem::Fill {
                    shape: Shape::Rect(Rect::new(0.0, 0.0, width, height)),
                    brush: Brush::Solid(Color::WHITE),
                    rule: FillRule::NonZero,
                });
                Arc::new(l)
            })
            .clone()
    }
}

/// The PDF viewers shown in frames of a page (`<embed>`, `<object>`,
/// same-process `<iframe>`), shared by the page's engine and its frames'
/// engines.
///
/// A frame's PDF arrives as bytes (`Loader::fetch_frame`); the renderer
/// opens it and hands the page a viewer document (`viewer_html` with a
/// token) to parse into the frame. Which DOM document that becomes is
/// known only once the page has parsed it, so the view waits in `pending`
/// until a frame engine meets a document whose root carries the token and
/// whose URL is the PDF's ([`PdfFrames::view_for`]). Each lookup checks the
/// token again (node ids are reused after a document is freed).
#[derive(Debug, Default)]
pub struct PdfFrames {
    pending: Vec<(String, Rc<PdfView>)>,
    docs: HashMap<rustomium_dom::NodeId, Rc<PdfView>>,
}

/// Views waiting for their document, at most (older ones are dropped).
const MAX_PENDING_FRAMES: usize = 16;

impl PdfFrames {
    /// A viewer document with `token` for `view` is on its way.
    pub fn expect(&mut self, url: String, view: Rc<PdfView>) {
        if self.pending.len() >= MAX_PENDING_FRAMES {
            self.pending.remove(0);
        }
        self.pending.push((url, view));
    }

    /// The view of the frame document `doc`, if it is a PDF viewer.
    pub fn view_for(
        &mut self,
        dom: &rustomium_dom::Dom,
        doc: rustomium_dom::NodeId,
    ) -> Option<Rc<PdfView>> {
        if self.docs.is_empty() && self.pending.is_empty() {
            return None;
        }
        let token = dom
            .document_element(doc)
            .and_then(|r| dom.get_attribute(r, "data-pdf-viewer"))?;
        if let Some(v) = self.docs.get(&doc) {
            return (v.token() == Some(token)).then(|| v.clone());
        }
        let url = dom.document_data(doc).and_then(|d| d.url.as_deref())?;
        let i = self
            .pending
            .iter()
            .position(|(u, v)| v.token() == Some(token) && u == url)?;
        let (_, view) = self.pending.remove(i);
        self.docs.insert(doc, view.clone());
        Some(view)
    }

    /// The view bound to `doc` (no new binding).
    pub fn bound(
        &self,
        dom: &rustomium_dom::Dom,
        doc: rustomium_dom::NodeId,
    ) -> Option<Rc<PdfView>> {
        let v = self.docs.get(&doc)?;
        let token = dom
            .document_element(doc)
            .and_then(|r| dom.get_attribute(r, "data-pdf-viewer"))?;
        (v.token() == Some(token)).then(|| v.clone())
    }

    /// Drops the views of documents that are gone.
    pub fn prune(&mut self, dom: &rustomium_dom::Dom) {
        self.docs.retain(|&d, v| {
            dom.contains(d)
                && dom
                    .document_element(d)
                    .and_then(|r| dom.get_attribute(r, "data-pdf-viewer"))
                    .is_some_and(|t| v.token() == Some(t))
        });
    }

    /// Number of bound views (tests).
    pub fn bound_count(&self) -> usize {
        self.docs.len()
    }
}

/// A token for a framed viewer document: unpredictable, so a page cannot
/// forge a document that would be taken for the viewer.
pub fn new_token() -> String {
    use std::hash::{BuildHasher, Hasher};
    let mut h = std::collections::hash_map::RandomState::new().build_hasher();
    h.write_u64(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos() as u64),
    );
    format!("{:016x}", h.finish())
}

/// Whether a raster at `have` device px per point serves `want` (within
/// rounding, or both at the raster size cap).
fn same_scale(have: f32, want: f32, size: Option<(f32, f32)>) -> bool {
    if (have - want).abs() <= want * 0.02 {
        return true;
    }
    let Some((w, h)) = size else { return false };
    let px = |s: f32| f64::from(w * s) * f64::from(h * s);
    px(have) >= MAX_RASTER_PIXELS as f64 * 0.95 && px(want) >= px(have)
}

#[cfg(test)]
#[path = "pdf_tests.rs"]
pub(crate) mod tests;
