//! PDF writer: display lists to vector PDF (docs/design-printing.md §4).
//!
//! [`PdfWriter`] turns one [`DisplayList`] per page (CSS px, y down, the
//! page box's top left at the origin) into PDF content: paths, borders,
//! gradients (shadings), clips, transforms, opacity and blend groups,
//! images (JPEG for photos when an encoder is given, Flate otherwise, soft
//! masks for alpha), text as text in embedded subset fonts with ToUnicode
//! maps (see the `font` module), link annotations and the document information.
//!
//! What PDF cannot express this way is drawn as an image, item by item
//! (blurred shadows, sweep and repeating gradients, colour glyphs, videos,
//! masks): the item alone is rendered with the CPU renderer at
//! [`PdfOptions::raster_dpi`] and placed where it goes, inside the
//! current clip and group.

#![forbid(unsafe_code)]

mod cff;
mod content;
mod font;
mod object;
mod truetype;
mod unicode;

use std::collections::{BTreeMap, HashMap};
use std::fmt::Write as _;

use rustomium_gfx::{DisplayList, NoVideo, Rect, VideoFrames};

use crate::object::{FileWriter, Ref, num, text_string};

/// Most pages in one document.
pub const MAX_PAGES: usize = 10_000;

/// A JPEG encoder: (width, height, straight RGBA, quality 0–1).
pub type JpegEncoder = fn(u32, u32, &[u8], f64) -> Option<Vec<u8>>;

/// About the document (the information dictionary).
#[derive(Debug, Clone, Default)]
pub struct Metadata {
    /// The title (also shown by viewers instead of the file name).
    pub title: String,
    /// The author.
    pub author: String,
    /// The subject (e.g. the page's URL).
    pub subject: String,
    /// The program that made the content.
    pub creator: String,
    /// Creation time, seconds since the Unix epoch (UTC).
    pub created: Option<u64>,
}

/// Where a link goes.
#[derive(Debug, Clone, PartialEq)]
pub enum LinkTarget {
    /// A URL.
    Url(String),
    /// A page of this document (index) and a y position on it (CSS px).
    Page(u32, f32),
}

/// A link: a rectangle on a page (CSS px) and its target.
#[derive(Debug, Clone, PartialEq)]
pub struct Link {
    /// The clickable area.
    pub rect: Rect,
    /// The target.
    pub target: LinkTarget,
}

/// How pages are written.
pub struct PdfOptions<'a> {
    /// Resolution of the images of items drawn as images.
    pub raster_dpi: f32,
    /// The current frames of videos (drawn as images).
    pub videos: &'a dyn VideoFrames,
    /// A JPEG encoder for photographic images (`None`: Flate only).
    pub jpeg: Option<JpegEncoder>,
}

impl std::fmt::Debug for PdfOptions<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PdfOptions")
            .field("raster_dpi", &self.raster_dpi)
            .field("jpeg", &self.jpeg.is_some())
            .finish_non_exhaustive()
    }
}

impl Default for PdfOptions<'_> {
    fn default() -> Self {
        PdfOptions {
            raster_dpi: 200.0,
            videos: &NoVideo,
            jpeg: None,
        }
    }
}

/// What the writer did, for tests and logs.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Stats {
    /// Items drawn as images because PDF cannot express them.
    pub rasterized: usize,
    /// Glyphs written as text.
    pub glyphs: usize,
    /// Images embedded.
    pub images: usize,
}

/// A page waiting for the end of the document.
#[derive(Debug)]
struct Page {
    obj: Ref,
    content: Ref,
    size_pt: (f32, f32),
    links: Vec<Link>,
}

/// Names of the document's resources (one dictionary shared by all pages
/// and groups).
#[derive(Debug, Default)]
pub(crate) struct Resources {
    pub(crate) fonts: BTreeMap<Ref, String>,
    pub(crate) xobjects: BTreeMap<Ref, String>,
    pub(crate) gstates: HashMap<String, (Ref, String)>,
    pub(crate) shadings: BTreeMap<Ref, String>,
}

impl Resources {
    pub(crate) fn font(&mut self, r: Ref) -> String {
        let n = self.fonts.len();
        self.fonts
            .entry(r)
            .or_insert_with(|| format!("F{n}"))
            .clone()
    }

    pub(crate) fn xobject(&mut self, r: Ref) -> String {
        let n = self.xobjects.len();
        self.xobjects
            .entry(r)
            .or_insert_with(|| format!("X{n}"))
            .clone()
    }

    pub(crate) fn shading(&mut self, r: Ref) -> String {
        let n = self.shadings.len();
        self.shadings
            .entry(r)
            .or_insert_with(|| format!("S{n}"))
            .clone()
    }
}

/// A PDF document being written, page by page.
#[derive(Debug)]
pub struct PdfWriter {
    pub(crate) file: FileWriter,
    pub(crate) fonts: font::Fonts,
    pub(crate) resources: Resources,
    pub(crate) resources_ref: Ref,
    /// Images already embedded (by image id).
    pub(crate) images: HashMap<u64, Ref>,
    pub(crate) stats: Stats,
    pages: Vec<Page>,
    pages_ref: Ref,
    meta: Metadata,
}

impl PdfWriter {
    /// A new document.
    pub fn new(meta: Metadata) -> PdfWriter {
        let mut file = FileWriter::new();
        let pages_ref = file.alloc();
        let resources_ref = file.alloc();
        PdfWriter {
            file,
            fonts: font::Fonts::default(),
            resources: Resources::default(),
            resources_ref,
            images: HashMap::new(),
            stats: Stats::default(),
            pages: Vec::new(),
            pages_ref,
            meta,
        }
    }

    /// Adds a page of `size` CSS px showing `list`, with `links`.
    pub fn add_page(
        &mut self,
        size: (f32, f32),
        list: &DisplayList,
        links: &[Link],
        options: &PdfOptions<'_>,
    ) {
        if self.pages.len() >= MAX_PAGES {
            return;
        }
        let size = (
            if size.0.is_finite() {
                size.0.clamp(1.0, 20_000.0)
            } else {
                816.0
            },
            if size.1.is_finite() {
                size.1.clamp(1.0, 20_000.0)
            } else {
                1056.0
            },
        );
        let content = content::page_content(self, size, list, options);
        let content_ref = self.file.alloc();
        self.file.stream(content_ref, "", content.as_bytes(), true);
        let obj = self.file.alloc();
        self.pages.push(Page {
            obj,
            content: content_ref,
            size_pt: (size.0 * 0.75, size.1 * 0.75),
            links: links.iter().take(10_000).cloned().collect(),
        });
    }

    /// What was written so far.
    pub fn stats(&self) -> Stats {
        self.stats
    }

    /// The finished file.
    pub fn finish(mut self) -> Vec<u8> {
        self.fonts.finish(&mut self.file);
        // Pages and their links.
        let page_refs: Vec<Ref> = self.pages.iter().map(|p| p.obj).collect();
        for p in &self.pages {
            let mut annots = Vec::new();
            for l in &p.links {
                let r = l.rect;
                let (x0, x1) = (r.x0.min(r.x1) * 0.75, r.x0.max(r.x1) * 0.75);
                let (y0, y1) = (
                    p.size_pt.1 - r.y0.max(r.y1) * 0.75,
                    p.size_pt.1 - r.y0.min(r.y1) * 0.75,
                );
                if !(x0.is_finite() && x1.is_finite() && y0.is_finite() && y1.is_finite()) {
                    continue;
                }
                let action = match &l.target {
                    LinkTarget::Url(u) => {
                        let u: String = u
                            .chars()
                            .filter(|c| c.is_ascii_graphic())
                            .take(8192)
                            .collect();
                        format!("/A << /S /URI /URI {} >>", text_string(&u))
                    }
                    LinkTarget::Page(i, y) => {
                        let Some(target) = self.pages.get(*i as usize) else {
                            continue;
                        };
                        let top = target.size_pt.1 - y * 0.75;
                        format!("/Dest [{} /XYZ null {} null]", target.obj, num(top))
                    }
                };
                let a = self.file.alloc();
                self.file.object(
                    a,
                    &format!(
                        "<< /Type /Annot /Subtype /Link /Rect [{} {} {} {}] /Border [0 0 0] {action} >>",
                        num(x0),
                        num(y0),
                        num(x1),
                        num(y1)
                    ),
                );
                annots.push(a.to_string());
            }
            let annots = if annots.is_empty() {
                String::new()
            } else {
                format!(" /Annots [{}]", annots.join(" "))
            };
            self.file.object(
                p.obj,
                &format!(
                    "<< /Type /Page /Parent {} /MediaBox [0 0 {} {}] /Resources {} /Contents {}{annots} >>",
                    self.pages_ref,
                    num(p.size_pt.0),
                    num(p.size_pt.1),
                    self.resources_ref,
                    p.content
                ),
            );
        }
        let kids: Vec<String> = page_refs.iter().map(Ref::to_string).collect();
        self.file.object(
            self.pages_ref,
            &format!(
                "<< /Type /Pages /Kids [{}] /Count {} >>",
                kids.join(" "),
                kids.len()
            ),
        );
        // The shared resources.
        let mut res = String::from("<< /ProcSet [/PDF /Text /ImageB /ImageC]");
        let mut dict = |key: &str, entries: Vec<(String, Ref)>| {
            if entries.is_empty() {
                return;
            }
            let _ = write!(res, " /{key} <<");
            for (n, r) in entries {
                let _ = write!(res, " /{n} {r}");
            }
            res.push_str(" >>");
        };
        dict(
            "Font",
            self.resources
                .fonts
                .iter()
                .map(|(r, n)| (n.clone(), *r))
                .collect(),
        );
        dict(
            "XObject",
            self.resources
                .xobjects
                .iter()
                .map(|(r, n)| (n.clone(), *r))
                .collect(),
        );
        let mut gs: Vec<(String, Ref)> = self
            .resources
            .gstates
            .values()
            .map(|(r, n)| (n.clone(), *r))
            .collect();
        gs.sort();
        dict("ExtGState", gs);
        dict(
            "Shading",
            self.resources
                .shadings
                .iter()
                .map(|(r, n)| (n.clone(), *r))
                .collect(),
        );
        res.push_str(" >>");
        self.file.object(self.resources_ref, &res);
        // Catalog and information.
        let catalog = self.file.alloc();
        self.file.object(
            catalog,
            &format!(
                "<< /Type /Catalog /Pages {} /ViewerPreferences << /DisplayDocTitle true >> >>",
                self.pages_ref
            ),
        );
        let info = self.file.alloc();
        let mut i = String::from("<< /Producer (rustOmium)");
        for (key, value) in [
            ("Title", &self.meta.title),
            ("Author", &self.meta.author),
            ("Subject", &self.meta.subject),
            ("Creator", &self.meta.creator),
        ] {
            if !value.is_empty() {
                let _ = write!(i, " /{key} {}", text_string(value));
            }
        }
        if let Some(t) = self.meta.created {
            let _ = write!(i, " /CreationDate ({})", pdf_date(t));
        }
        i.push_str(" >>");
        self.file.object(info, &i);
        let id = document_id(&self.meta, self.pages.len());
        self.file.finish(catalog, info, &id)
    }
}

/// A PDF date (`D:YYYYMMDDHHmmSSZ`) for Unix time `t`.
fn pdf_date(t: u64) -> String {
    let days = (t / 86_400) as i64;
    let secs = t % 86_400;
    // Civil from days (Howard Hinnant's algorithm).
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!(
        "D:{y:04}{m:02}{d:02}{:02}{:02}{:02}Z",
        secs / 3600,
        secs / 60 % 60,
        secs % 60
    )
}

/// A file identifier from the metadata.
fn document_id(meta: &Metadata, pages: usize) -> [u8; 16] {
    let mut h1: u64 = 0xcbf2_9ce4_8422_2325;
    let mut h2: u64 = 0x8422_2325_cbf2_9ce4;
    let data = format!(
        "{}\u{0}{}\u{0}{:?}\u{0}{pages}",
        meta.title, meta.subject, meta.created
    );
    for b in data.bytes() {
        h1 = (h1 ^ u64::from(b)).wrapping_mul(0x100_0000_01b3);
        h2 = (h2 ^ u64::from(b))
            .wrapping_mul(0x0000_0100_0000_01b3)
            .rotate_left(5);
    }
    let mut id = [0u8; 16];
    id[..8].copy_from_slice(&h1.to_be_bytes());
    id[8..].copy_from_slice(&h2.to_be_bytes());
    id
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dates() {
        assert_eq!(pdf_date(0), "D:19700101000000Z");
        assert_eq!(pdf_date(1_798_761_600), "D:20270101000000Z");
        assert_eq!(pdf_date(951_782_400 + 3661), "D:20000229010101Z");
    }
}
