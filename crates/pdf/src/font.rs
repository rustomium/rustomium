//! Fonts of the document: each face used is embedded once, as a subset.
//!
//! - TrueType outlines (`glyf`, default instance): a Type0 font with a
//!   CIDFontType2 descendant (`FontFile2`), CIDs are glyph ids.
//! - CFF outlines (default instance): a Type0 font with a CIDFontType0
//!   descendant (`FontFile3 /CIDFontType0C`), CIDs are glyph ids (or the
//!   charset's CIDs for CID-keyed fonts).
//! - Anything else with outlines (variable instances, CFF2): Type3 fonts
//!   whose glyph procedures draw the outlines skrifa produces.
//!
//! Every font has a ToUnicode map (see [`crate::unicode`]), so the text
//! can be selected, searched and copied. Colour and bitmap glyphs cannot
//! be fonts here: [`Fonts::glyph`] returns `None` and the caller draws the
//! run as an image.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fmt::Write as _;

use rustomium_text::Font;
use skrifa::instance::{LocationRef, NormalizedCoord, Size};
use skrifa::outline::{DrawSettings, OutlinePen};
use skrifa::raw::TableProvider;
use skrifa::raw::types::Tag;
use skrifa::{GlyphId, MetadataProvider};

use crate::object::{FileWriter, Ref, name, num};

/// How a face is embedded.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    TrueType,
    Cff,
    Type3,
}

/// A glyph as text: the font resource and the code.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct PdfGlyph {
    /// The font object (a resource).
    pub(crate) font: Ref,
    /// The character code.
    pub(crate) code: u16,
    /// Whether codes are two bytes (Type0) or one (Type3).
    pub(crate) two_bytes: bool,
    /// The advance in 1/1000 em.
    pub(crate) width: f32,
}

#[derive(Debug)]
struct Type3Block {
    font: Ref,
    glyphs: Vec<u16>,
}

#[derive(Debug)]
struct Entry {
    font: Font,
    kind: Kind,
    upem: f32,
    /// Type0 fonts: the font object.
    type0: Option<Ref>,
    /// Glyphs used (glyph id → code), with their advances.
    used: BTreeMap<u16, (u16, f32)>,
    /// CID-keyed CFF: the CID of each glyph.
    gid_to_cid: Option<Vec<u16>>,
    /// Type3: blocks of 256 glyphs.
    blocks: Vec<Type3Block>,
    /// Glyphs that cannot be drawn as text.
    unusable: BTreeSet<u16>,
}

/// The fonts of a document.
#[derive(Debug, Default)]
pub(crate) struct Fonts {
    entries: Vec<Entry>,
    by_key: HashMap<(u64, u32, Vec<i16>), usize>,
}

/// The location of `font`'s instance.
fn coords(font: &Font) -> Vec<NormalizedCoord> {
    font.normalized_coords()
        .iter()
        .map(|&c| NormalizedCoord::from_bits(c))
        .collect()
}

fn has_table(f: &skrifa::FontRef<'_>, tag: &[u8; 4]) -> bool {
    f.table_data(Tag::new(tag)).is_some()
}

impl Fonts {
    /// The PDF glyph for glyph `gid` of `font`; `None` if it can only be
    /// drawn as an image (colour or bitmap glyphs, unreadable fonts).
    pub(crate) fn glyph(
        &mut self,
        file: &mut FileWriter,
        font: &Font,
        gid: u32,
    ) -> Option<PdfGlyph> {
        let gid = u16::try_from(gid).ok()?;
        let key = (
            font.blob().id(),
            font.index(),
            font.normalized_coords().to_vec(),
        );
        let i = match self.by_key.get(&key) {
            Some(&i) => i,
            None => {
                let entry = Self::new_entry(font)?;
                self.entries.push(entry);
                let i = self.entries.len() - 1;
                self.by_key.insert(key, i);
                i
            }
        };
        let e = &mut self.entries[i];
        if e.unusable.contains(&gid) {
            return None;
        }
        let f = skrifa::FontRef::from_index(e.font.blob().as_ref(), e.font.index()).ok()?;
        if !e.used.contains_key(&gid) {
            let g = GlyphId::new(u32::from(gid));
            let bitmaps = f.bitmap_strikes();
            if f.color_glyphs().get(g).is_some()
                || (!bitmaps.is_empty() && bitmaps.glyph_for_size(Size::new(16.0), g).is_some())
                || u32::from(gid) >= u32::from(f.maxp().map(|m| m.num_glyphs()).unwrap_or(0))
            {
                e.unusable.insert(gid);
                return None;
            }
            let c = coords(&e.font);
            let advance = f
                .glyph_metrics(Size::unscaled(), LocationRef::new(&c))
                .advance_width(g)
                .unwrap_or(0.0);
            let width = advance * 1000.0 / e.upem;
            let code = match e.kind {
                Kind::TrueType => gid,
                Kind::Cff => match &e.gid_to_cid {
                    Some(map) => *map.get(usize::from(gid))?,
                    None => gid,
                },
                Kind::Type3 => {
                    if e.blocks.last().is_none_or(|b| b.glyphs.len() >= 256) {
                        e.blocks.push(Type3Block {
                            font: file.alloc(),
                            glyphs: Vec::new(),
                        });
                    }
                    let b = e.blocks.last_mut().expect("just pushed");
                    b.glyphs.push(gid);
                    (b.glyphs.len() - 1) as u16
                }
            };
            e.used.insert(gid, (code, width));
        }
        let (code, width) = e.used[&gid];
        let (font_ref, two_bytes) = match e.kind {
            Kind::Type3 => {
                let block = e
                    .blocks
                    .iter()
                    .find(|b| b.glyphs.get(usize::from(code)) == Some(&gid))?;
                (block.font, false)
            }
            _ => (*e.type0.get_or_insert_with(|| file.alloc()), true),
        };
        Some(PdfGlyph {
            font: font_ref,
            code,
            two_bytes,
            width,
        })
    }

    fn new_entry(font: &Font) -> Option<Entry> {
        let f = skrifa::FontRef::from_index(font.blob().as_ref(), font.index()).ok()?;
        let upem = f32::from(f.head().ok()?.units_per_em().max(16));
        let instance = font.normalized_coords().iter().any(|&c| c != 0);
        let mut gid_to_cid = None;
        let kind = if !instance && has_table(&f, b"glyf") && has_table(&f, b"loca") {
            Kind::TrueType
        } else if !instance
            && let Some(cff) = f.table_data(Tag::new(b"CFF "))
            && let Some(parsed) = crate::cff::subset(cff.as_bytes(), &BTreeSet::new())
        {
            gid_to_cid = parsed.gid_to_cid;
            Kind::Cff
        } else {
            Kind::Type3
        };
        Some(Entry {
            font: font.clone(),
            kind,
            upem,
            type0: None,
            used: BTreeMap::new(),
            gid_to_cid,
            blocks: Vec::new(),
            unusable: BTreeSet::new(),
        })
    }

    /// Writes the fonts used.
    pub(crate) fn finish(&self, file: &mut FileWriter) {
        for (n, e) in self.entries.iter().enumerate() {
            if e.used.is_empty() {
                continue;
            }
            let Ok(f) = skrifa::FontRef::from_index(e.font.blob().as_ref(), e.font.index()) else {
                continue;
            };
            let text = crate::unicode::glyph_text(&f);
            match e.kind {
                Kind::Type3 => write_type3(file, e, &f, &text),
                _ => write_type0(file, n, e, &f, &text),
            }
        }
    }
}

/// The font's PostScript name, for `/BaseFont`.
fn base_name(f: &skrifa::FontRef<'_>, font: &Font) -> String {
    let ps = f
        .localized_strings(skrifa::string::StringId::POSTSCRIPT_NAME)
        .english_or_first()
        .map(|s| s.to_string())
        .unwrap_or_else(|| font.family_name().to_owned());
    let clean: String = ps
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '-')
        .take(60)
        .collect();
    if clean.is_empty() {
        "Font".into()
    } else {
        clean
    }
}

/// A subset tag (six capital letters) for font `n` with these glyphs.
fn subset_tag(n: usize, used: &BTreeMap<u16, (u16, f32)>) -> String {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325 ^ n as u64;
    for g in used.keys() {
        h = (h ^ u64::from(*g)).wrapping_mul(0x100_0000_01b3);
    }
    (0..6)
        .map(|i| char::from(b'A' + ((h >> (i * 5)) % 26) as u8))
        .collect()
}

/// The descriptor's metrics: bbox, ascent, descent, cap height, italic
/// angle (1/1000 em).
fn metrics(f: &skrifa::FontRef<'_>, font: &Font, upem: f32) -> ([f32; 4], f32, f32, f32, f32) {
    let c = coords(font);
    let m = f.metrics(Size::unscaled(), LocationRef::new(&c));
    let k = 1000.0 / upem;
    let bbox = m
        .bounds
        .map(|b| [b.x_min * k, b.y_min * k, b.x_max * k, b.y_max * k])
        .unwrap_or([0.0, m.descent * k, 1000.0, m.ascent * k]);
    let cap = m.cap_height.unwrap_or(m.ascent) * k;
    (bbox, m.ascent * k, m.descent * k, cap, m.italic_angle)
}

fn write_type0(
    file: &mut FileWriter,
    n: usize,
    e: &Entry,
    f: &skrifa::FontRef<'_>,
    text: &HashMap<u32, String>,
) {
    let Some(type0) = e.type0 else { return };
    let used: BTreeSet<u16> = e.used.keys().copied().collect();
    let program = match e.kind {
        Kind::TrueType => crate::truetype::subset(f, &used).map(|d| (d, "/FontFile2", "")),
        Kind::Cff => f
            .table_data(Tag::new(b"CFF "))
            .and_then(|cff| crate::cff::subset(cff.as_bytes(), &used))
            .map(|c| (c.data, "/FontFile3", "/Subtype /CIDFontType0C")),
        Kind::Type3 => None,
    };
    let base = format!("{}+{}", subset_tag(n, &e.used), base_name(f, &e.font));
    let (bbox, ascent, descent, cap, italic) = metrics(f, &e.font, e.upem);
    let descriptor = file.alloc();
    let cid = file.alloc();
    let to_unicode = file.alloc();
    let mut font_file = String::new();
    if let Some((data, key, subtype)) = &program {
        let r = file.alloc();
        let extra = if *key == "/FontFile2" {
            format!("/Length1 {}", data.len())
        } else {
            (*subtype).to_owned()
        };
        file.stream(r, &extra, data, true);
        font_file = format!("{key} {r}");
    }
    let flags = 4 | if italic != 0.0 { 64 } else { 0 };
    file.object(
        descriptor,
        &format!(
            "<< /Type /FontDescriptor /FontName {} /Flags {flags} /FontBBox [{} {} {} {}] \
             /ItalicAngle {} /Ascent {} /Descent {} /CapHeight {} /StemV 80 {font_file} >>",
            name(&base),
            num(bbox[0]),
            num(bbox[1]),
            num(bbox[2]),
            num(bbox[3]),
            num(italic),
            num(ascent),
            num(descent),
            num(cap),
        ),
    );
    // Widths by code.
    let mut by_code: Vec<(u16, f32)> = e.used.values().copied().collect();
    by_code.sort_by_key(|c| c.0);
    let mut w = String::from("[");
    for (code, width) in &by_code {
        let _ = write!(w, " {code} [{}]", num(*width));
    }
    w.push_str(" ]");
    let (subtype, gid_map) = match e.kind {
        Kind::TrueType => ("/CIDFontType2", " /CIDToGIDMap /Identity"),
        _ => ("/CIDFontType0", ""),
    };
    file.object(
        cid,
        &format!(
            "<< /Type /Font /Subtype {subtype} /BaseFont {} /CIDSystemInfo << /Registry (Adobe) \
             /Ordering (Identity) /Supplement 0 >> /FontDescriptor {descriptor} /DW 0 /W {w}{gid_map} >>",
            name(&base)
        ),
    );
    let entries: Vec<(u32, String)> = e
        .used
        .iter()
        .filter_map(|(gid, (code, _))| {
            Some((u32::from(*code), text.get(&u32::from(*gid))?.clone()))
        })
        .collect();
    let mut entries = entries;
    entries.sort_by_key(|e| e.0);
    let cmap = crate::unicode::to_unicode_cmap(&entries, 2);
    file.stream(to_unicode, "", cmap.as_bytes(), true);
    file.object(
        type0,
        &format!(
            "<< /Type /Font /Subtype /Type0 /BaseFont {} /Encoding /Identity-H \
             /DescendantFonts [{cid}] /ToUnicode {to_unicode} >>",
            name(&base)
        ),
    );
}

/// Draws an outline into a content stream (glyph space: 1000 units per em).
struct ContentPen<'a> {
    out: &'a mut String,
    scale: f32,
    bounds: Option<[f32; 4]>,
    /// The current point (font units).
    at: (f32, f32),
}

impl ContentPen<'_> {
    fn point(&mut self, x: f32, y: f32) {
        self.at = (x, y);
        let (x, y) = (x * self.scale, y * self.scale);
        let b = self.bounds.get_or_insert([x, y, x, y]);
        b[0] = b[0].min(x);
        b[1] = b[1].min(y);
        b[2] = b[2].max(x);
        b[3] = b[3].max(y);
        crate::object::push_num(self.out, x);
        self.out.push(' ');
        crate::object::push_num(self.out, y);
        self.out.push(' ');
    }
}

impl OutlinePen for ContentPen<'_> {
    fn move_to(&mut self, x: f32, y: f32) {
        self.point(x, y);
        self.out.push_str("m\n");
    }
    fn line_to(&mut self, x: f32, y: f32) {
        self.point(x, y);
        self.out.push_str("l\n");
    }
    fn quad_to(&mut self, cx0: f32, cy0: f32, x: f32, y: f32) {
        // (PDF has cubics only: degree elevation.)
        let (x0, y0) = self.at;
        self.point(x0 + (cx0 - x0) * 2.0 / 3.0, y0 + (cy0 - y0) * 2.0 / 3.0);
        self.point(x + (cx0 - x) * 2.0 / 3.0, y + (cy0 - y) * 2.0 / 3.0);
        self.point(x, y);
        self.out.push_str("c\n");
    }
    fn curve_to(&mut self, cx0: f32, cy0: f32, cx1: f32, cy1: f32, x: f32, y: f32) {
        self.point(cx0, cy0);
        self.point(cx1, cy1);
        self.point(x, y);
        self.out.push_str("c\n");
    }
    fn close(&mut self) {
        self.out.push_str("h\n");
    }
}

fn write_type3(
    file: &mut FileWriter,
    e: &Entry,
    f: &skrifa::FontRef<'_>,
    text: &HashMap<u32, String>,
) {
    let c = coords(&e.font);
    let outlines = f.outline_glyphs();
    let scale = 1000.0 / e.upem;
    for block in &e.blocks {
        let mut procs = String::from("<<");
        let mut widths = String::from("[");
        let mut font_bbox = [0.0f32, 0.0, 0.0, 0.0];
        let mut entries = Vec::new();
        for (code, gid) in block.glyphs.iter().enumerate() {
            let width = e.used.get(gid).map(|u| u.1).unwrap_or(0.0);
            let mut path = String::new();
            let mut pen = ContentPen {
                out: &mut path,
                scale,
                bounds: None,
                at: (0.0, 0.0),
            };
            if let Some(o) = outlines.get(GlyphId::new(u32::from(*gid))) {
                let _ = o.draw(
                    DrawSettings::unhinted(Size::unscaled(), LocationRef::new(&c)),
                    &mut pen,
                );
            }
            let b = pen.bounds.unwrap_or([0.0; 4]);
            for i in 0..2 {
                font_bbox[i] = font_bbox[i].min(b[i]);
                font_bbox[i + 2] = font_bbox[i + 2].max(b[i + 2]);
            }
            let body = format!(
                "{} 0 {} {} {} {} d1\n{}f\n",
                num(width),
                num(b[0]),
                num(b[1]),
                num(b[2]),
                num(b[3]),
                path
            );
            let r = file.alloc();
            file.stream(r, "", body.as_bytes(), true);
            let _ = write!(procs, " /g{code} {r}");
            let _ = write!(widths, " {}", num(width));
            if let Some(t) = text.get(&u32::from(*gid)) {
                entries.push((code as u32, t.clone()));
            }
        }
        procs.push_str(" >>");
        widths.push_str(" ]");
        let names: String = (0..block.glyphs.len()).map(|i| format!(" /g{i}")).collect();
        let to_unicode = file.alloc();
        file.stream(
            to_unicode,
            "",
            crate::unicode::to_unicode_cmap(&entries, 1).as_bytes(),
            true,
        );
        file.object(
            block.font,
            &format!(
                "<< /Type /Font /Subtype /Type3 /FontBBox [{} {} {} {}] \
                 /FontMatrix [0.001 0 0 0.001 0 0] /CharProcs {procs} \
                 /Encoding << /Type /Encoding /Differences [0{names}] >> /FirstChar 0 \
                 /LastChar {} /Widths {widths} /ToUnicode {to_unicode} /Resources << >> >>",
                num(font_bbox[0]),
                num(font_bbox[1]),
                num(font_bbox[2]),
                num(font_bbox[3]),
                block.glyphs.len().saturating_sub(1),
            ),
        );
    }
}
