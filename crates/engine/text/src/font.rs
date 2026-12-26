//! Font handles, font stacks and metrics.

use std::fmt;
use std::sync::{Arc, Mutex};

use skrifa::MetadataProvider;
use skrifa::instance::{LocationRef, NormalizedCoord, Size};

pub use fontique::Blob;

/// A CSS-like font weight (1–1000; 400 is normal, 700 is bold).
#[derive(Clone, Copy, Debug, PartialEq, PartialOrd)]
pub struct FontWeight(pub f32);

impl FontWeight {
    /// Thin (100).
    pub const THIN: Self = Self(100.0);
    /// Light (300).
    pub const LIGHT: Self = Self(300.0);
    /// Normal (400).
    pub const NORMAL: Self = Self(400.0);
    /// Medium (500).
    pub const MEDIUM: Self = Self(500.0);
    /// Semi-bold (600).
    pub const SEMI_BOLD: Self = Self(600.0);
    /// Bold (700).
    pub const BOLD: Self = Self(700.0);
    /// Black (900).
    pub const BLACK: Self = Self(900.0);
}

impl Default for FontWeight {
    fn default() -> Self {
        Self::NORMAL
    }
}

/// One entry of a font stack (`font-family` list).
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum FontFamily {
    /// A family name such as `"Segoe UI"`.
    Named(Arc<str>),
    /// The generic `sans-serif` family.
    SansSerif,
    /// The generic `serif` family.
    Serif,
    /// The generic `monospace` family.
    Monospace,
    /// The generic `system-ui` family (the platform UI font).
    SystemUi,
}

impl FontFamily {
    /// Creates a named family.
    pub fn named(name: &str) -> Self {
        Self::Named(Arc::from(name))
    }
}

/// An OpenType feature setting such as `liga=0` or `tnum=1`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct FontFeature {
    /// Four-byte OpenType feature tag.
    pub tag: [u8; 4],
    /// Feature value (0 disables, 1 enables, larger values pick alternates).
    pub value: u32,
}

impl FontFeature {
    /// Creates a feature setting from a tag such as `b"tnum"`.
    pub const fn new(tag: &[u8; 4], value: u32) -> Self {
        Self { tag: *tag, value }
    }
}

/// Small caps to synthesize when a face has no small-cap glyphs (CSS
/// `font-variant-caps` with `font-synthesis-small-caps: auto`):
/// lowercase letters are drawn as uppercase ones at a smaller size.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum SmallCaps {
    /// None.
    #[default]
    None,
    /// `small-caps` / `petite-caps` (faces without `smcp`).
    Lowercase,
    /// `all-small-caps` / `all-petite-caps`: uppercase letters too (faces
    /// without `smcp` and `c2sc`).
    All,
}

/// A variation axis setting such as `wght=650` (CSS
/// `font-variation-settings`). Axes a face does not have are ignored.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct FontVariation {
    /// Four-byte OpenType axis tag.
    pub tag: [u8; 4],
    /// Axis value, in design units.
    pub value: f32,
}

impl FontVariation {
    /// Creates an axis setting from a tag such as `b"wght"`.
    pub const fn new(tag: &[u8; 4], value: f32) -> Self {
        Self { tag: *tag, value }
    }
}

/// Style parameters for shaping a run of text.
#[derive(Clone, Debug, PartialEq)]
pub struct TextStyle {
    /// Ordered font stack; the bundled fallback family is always tried last.
    pub families: Vec<FontFamily>,
    /// Font size in pixels (CSS px).
    pub size: f32,
    /// Font weight.
    pub weight: FontWeight,
    /// Whether an italic face is requested.
    pub italic: bool,
    /// BCP 47 language tag (affects shaping of some scripts and fallback).
    pub language: Option<String>,
    /// OpenType feature settings.
    pub features: Vec<FontFeature>,
    /// Variation axis settings, applied in order to faces that have the
    /// axis (shaping and drawing use the varied instance).
    pub variations: Vec<FontVariation>,
    /// Whether the `opsz` axis follows the font size (CSS
    /// `font-optical-sizing: auto`) unless `variations` sets it.
    pub optical_sizing: bool,
    /// The size `opsz` follows under [`TextStyle::optical_sizing`] when
    /// it is not `size`: SVG text, shaped in user units, is drawn scaled
    /// by its transforms and takes the design of its size on the canvas.
    pub optical_size: Option<f32>,
    /// Whether bold may be synthesized for a face without one (CSS
    /// `font-synthesis-weight`).
    pub synthesize_bold: bool,
    /// Whether italics may be synthesized (slanted) for a face without
    /// them (CSS `font-synthesis-style`).
    pub synthesize_italic: bool,
    /// Small caps to synthesize for faces without them.
    pub small_caps: SmallCaps,
}

impl TextStyle {
    /// A `system-ui, sans-serif` style at the given size.
    pub fn ui(size: f32) -> Self {
        Self {
            families: vec![FontFamily::SystemUi, FontFamily::SansSerif],
            size,
            ..Self::default()
        }
    }

    /// Returns a copy with a different weight.
    pub fn with_weight(mut self, weight: FontWeight) -> Self {
        self.weight = weight;
        self
    }

    /// Returns a copy with a different size.
    pub fn with_size(mut self, size: f32) -> Self {
        self.size = size;
        self
    }
}

impl Default for TextStyle {
    fn default() -> Self {
        Self {
            families: vec![FontFamily::SansSerif],
            size: 16.0,
            weight: FontWeight::NORMAL,
            italic: false,
            language: None,
            features: Vec::new(),
            variations: Vec::new(),
            optical_sizing: false,
            optical_size: None,
            synthesize_bold: true,
            synthesize_italic: true,
            small_caps: SmallCaps::None,
        }
    }
}

/// Vertical font metrics scaled to a font size, in pixels.
///
/// `ascent` and `descent` are both positive distances from the baseline.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct FontMetrics {
    /// Units per em of the font.
    pub units_per_em: u16,
    /// Distance from the baseline to the top of the line box.
    pub ascent: f32,
    /// Distance from the baseline to the bottom of the line box.
    pub descent: f32,
    /// Recommended extra gap between lines.
    pub line_gap: f32,
    /// Height of lowercase letters such as `x`.
    pub x_height: f32,
    /// Height of capital letters.
    pub cap_height: f32,
    /// Offset of the underline from the baseline (positive is below).
    pub underline_offset: f32,
    /// Thickness of the underline.
    pub underline_thickness: f32,
}

impl FontMetrics {
    /// `ascent + descent + line_gap`.
    pub fn line_height(&self) -> f32 {
        self.ascent + self.descent + self.line_gap
    }

    fn scale(&self, size: f32) -> Self {
        let s = size / f32::from(self.units_per_em.max(1));
        Self {
            units_per_em: self.units_per_em,
            ascent: self.ascent * s,
            descent: self.descent * s,
            line_gap: self.line_gap * s,
            x_height: self.x_height * s,
            cap_height: self.cap_height * s,
            underline_offset: self.underline_offset * s,
            underline_thickness: self.underline_thickness * s,
        }
    }
}

pub(crate) struct FontInner {
    pub(crate) id: u64,
    pub(crate) blob: Blob<u8>,
    pub(crate) index: u32,
    pub(crate) shaper: harfrust::Font,
    pub(crate) coords: Vec<i16>,
    /// The variation settings the face was loaded with.
    pub(crate) variations: Vec<([u8; 4], f32)>,
    /// The face's variation axes.
    pub(crate) axes: Vec<[u8; 4]>,
    pub(crate) family_name: String,
    pub(crate) unscaled: FontMetrics,
    pub(crate) embolden: bool,
    pub(crate) skew: Option<f32>,
    /// A web font's `unicode-range` (`None`: all code points).
    pub(crate) unicode_range: Option<Arc<[(u32, u32)]>>,
    /// A web font's `font-feature-settings` descriptor.
    pub(crate) face_features: Option<Arc<[FontFeature]>>,
    /// The face's GSUB feature tags (read on first use).
    pub(crate) gsub_features: std::sync::OnceLock<Vec<[u8; 4]>>,
    /// Whether no substitution or positioning involves the space glyph
    /// (read on first use, see [`crate::words`]).
    pub(crate) space_inert: std::sync::OnceLock<bool>,
    /// The content key of the installed font file the data was mapped
    /// from (system fonts, see [`crate::system`]).
    pub(crate) system_file: Option<u64>,
    /// For a face whose text is not drawn: the same face to draw
    /// (see [`FontContext::set_unseen_families`](crate::FontContext::set_unseen_families)).
    pub(crate) unseen: Option<Font>,
    /// Shaping plans built for this face (see [`Font::shape_plan`]).
    pub(crate) plans: Mutex<Vec<Arc<harfrust::ShapePlan>>>,
}

/// Most shaping plans kept per face: one per script, direction, language
/// and feature set in use (a page rarely needs more than a few).
const MAX_PLANS: usize = 16;

/// A loaded font face at one location in its design space.
///
/// Cheap to clone. Equality is identity of the underlying face instance.
#[derive(Clone)]
pub struct Font(pub(crate) Arc<FontInner>);

/// A path command of a glyph outline (see [`Font::glyph_outlines`]).
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum OutlineCommand {
    /// Starts a contour.
    MoveTo(f32, f32),
    /// A straight segment.
    LineTo(f32, f32),
    /// A quadratic segment (control, end).
    QuadTo(f32, f32, f32, f32),
    /// A cubic segment (two controls, end).
    CurveTo(f32, f32, f32, f32, f32, f32),
    /// Closes the contour.
    Close,
}

impl Font {
    pub(crate) fn load(
        id: u64,
        blob: Blob<u8>,
        index: u32,
        family_name: String,
        variations: &[(harfrust::Tag, f32)],
        embolden: bool,
        skew: Option<f32>,
    ) -> Option<Self> {
        let data: Arc<dyn AsRef<[u8]> + Send + Sync> = Arc::new(blob.clone());
        let base = harfrust::Font::new(data, index)?;
        let shaper = if variations.is_empty() {
            base
        } else {
            base.instance_builder()
                .variations(variations.iter().copied())
                .build()
        };
        let coords: Vec<i16> = shaper
            .normalized_coords()
            .iter()
            .map(|c| c.to_bits())
            .collect();
        let font_ref = skrifa::FontRef::from_index(blob.as_ref(), index).ok()?;
        let sk_coords: Vec<NormalizedCoord> = coords
            .iter()
            .map(|&c| NormalizedCoord::from_bits(c))
            .collect();
        let m = font_ref.metrics(Size::unscaled(), LocationRef::new(&sk_coords));
        let axes: Vec<[u8; 4]> = font_ref
            .axes()
            .iter()
            .map(|a| a.tag().to_be_bytes())
            .collect();
        let upem = m.units_per_em;
        let (ul_offset, ul_thickness) = m
            .underline
            .map(|u| (-u.offset, u.thickness))
            .unwrap_or((f32::from(upem) * 0.1, f32::from(upem) * 0.05));
        let unscaled = FontMetrics {
            units_per_em: upem,
            ascent: m.ascent,
            descent: -m.descent,
            line_gap: m.leading,
            x_height: m.x_height.unwrap_or(f32::from(upem) * 0.5),
            cap_height: m.cap_height.unwrap_or(f32::from(upem) * 0.7),
            underline_offset: ul_offset,
            underline_thickness: ul_thickness,
        };
        Some(Self(Arc::new(FontInner {
            id,
            blob,
            index,
            shaper,
            coords,
            variations: variations
                .iter()
                .map(|(t, v)| (t.to_be_bytes(), *v))
                .collect(),
            axes,
            family_name,
            unscaled,
            embolden,
            skew,
            unicode_range: None,
            face_features: None,
            gsub_features: std::sync::OnceLock::new(),
            space_inert: std::sync::OnceLock::new(),
            system_file: None,
            unseen: None,
            plans: Mutex::new(Vec::new()),
        })))
    }

    /// Rebuilds a face from what a display list needs to draw it: the font
    /// data, face index, normalized variation coordinates (F2Dot14 bits) and
    /// synthesis flags, e.g. after receiving them from a renderer process.
    /// `None` if the data is not a font. Shaping and metrics use the default
    /// instance; drawing uses `coords`.
    pub fn from_parts(
        id: u64,
        blob: Blob<u8>,
        index: u32,
        family_name: String,
        coords: &[i16],
        embolden: bool,
        skew: Option<f32>,
    ) -> Option<Self> {
        let mut font = Self::load(id, blob, index, family_name, &[], embolden, skew)?;
        if let Some(inner) = Arc::get_mut(&mut font.0) {
            inner.coords = coords.to_vec();
        }
        Some(font)
    }

    /// Limits a freshly loaded face to a web font's `unicode-range`.
    pub(crate) fn with_unicode_range(mut self, range: Option<Arc<[(u32, u32)]>>) -> Self {
        if let Some(inner) = Arc::get_mut(&mut self.0) {
            inner.unicode_range = range;
        }
        self
    }

    /// Sets a freshly loaded web face's `font-feature-settings` descriptor.
    pub(crate) fn with_face_features(mut self, features: Option<Arc<[FontFeature]>>) -> Self {
        if let Some(inner) = Arc::get_mut(&mut self.0) {
            inner.face_features = features;
        }
        self
    }

    /// Whether the face's glyph substitutions include feature `tag`.
    pub fn has_substitution(&self, tag: &[u8; 4]) -> bool {
        self.0
            .gsub_features
            .get_or_init(|| {
                use skrifa::raw::TableProvider;
                let Ok(font) = skrifa::FontRef::from_index(self.0.blob.as_ref(), self.0.index)
                else {
                    return Vec::new();
                };
                let Ok(list) = font.gsub().and_then(|g| g.feature_list()) else {
                    return Vec::new();
                };
                let mut tags: Vec<[u8; 4]> = list
                    .feature_records()
                    .iter()
                    .map(|r| r.feature_tag().to_be_bytes())
                    .collect();
                tags.sort_unstable();
                tags.dedup();
                tags
            })
            .binary_search(tag)
            .is_ok()
    }

    /// Whether text in this face can be shaped a word at a time: no
    /// glyph substitution or positioning involves the space glyph (see
    /// [`crate::words`]).
    pub(crate) fn space_is_inert(&self) -> bool {
        *self
            .0
            .space_inert
            .get_or_init(|| crate::words::space_is_inert(self.0.blob.as_ref(), self.0.index))
    }

    /// The features a web face's `font-feature-settings` descriptor sets
    /// (applied before the text's own).
    pub fn face_features(&self) -> &[FontFeature] {
        self.0.face_features.as_deref().unwrap_or(&[])
    }

    /// Records the installed font file a freshly loaded face comes from
    /// (its content key, see [`crate::content_key`]); no effect on a face
    /// that is already shared.
    pub fn with_system_file(mut self, file: Option<u64>) -> Self {
        if let Some(inner) = Arc::get_mut(&mut self.0) {
            inner.system_file = file;
        }
        self
    }

    /// Makes a freshly loaded face the one that stands for `font` where
    /// its text is not drawn.
    pub(crate) fn with_unseen(mut self, font: Font) -> Self {
        if let Some(inner) = Arc::get_mut(&mut self.0) {
            inner.unseen = Some(font);
        }
        self
    }

    /// Whether the text in this face takes its place but is not drawn: a
    /// fallback in the block period of a web font (CSS Fonts 4 §4.9.1,
    /// "invisible fallback font face").
    pub fn is_unseen(&self) -> bool {
        self.0.unseen.is_some()
    }

    /// The content key of the installed font file this face's data comes
    /// from, for system fonts: the browser holds the same file (see
    /// [`crate::shared_system_font`]), so a display list can name it
    /// instead of carrying its data.
    pub fn system_file(&self) -> Option<u64> {
        self.0.system_file
    }

    /// Unique identifier of this face instance within the process.
    pub fn id(&self) -> u64 {
        self.0.id
    }

    /// The raw font file data (shared, never copied).
    pub fn blob(&self) -> &Blob<u8> {
        &self.0.blob
    }

    /// Index of the face within a font collection file.
    pub fn index(&self) -> u32 {
        self.0.index
    }

    /// Normalized variation coordinates (F2Dot14 bits), empty for the default instance.
    pub fn normalized_coords(&self) -> &[i16] {
        &self.0.coords
    }

    /// Family name as reported by the font collection.
    pub fn family_name(&self) -> &str {
        &self.0.family_name
    }

    /// Whether the renderer should synthesize bold (no real bold face available).
    pub fn synthetic_bold(&self) -> bool {
        self.0.embolden
    }

    /// Synthetic oblique skew angle in degrees, if italics must be synthesized.
    pub fn synthetic_skew(&self) -> Option<f32> {
        self.0.skew
    }

    /// Units per em.
    pub fn units_per_em(&self) -> u16 {
        self.0.unscaled.units_per_em
    }

    /// Vertical metrics scaled to `size` pixels.
    pub fn metrics(&self, size: f32) -> FontMetrics {
        self.0.unscaled.scale(size)
    }

    /// The box `[x0, y0, x1, y1]` (y down, as drawn) that contains the
    /// control points of the unhinted outlines of `glyphs`, each placed with
    /// its baseline origin at `(x, y)`, at `size` pixels and this face's
    /// variation coordinates (as a glyph run draws them). `Some(None)` when
    /// no glyph has an outline; `None` when the extent is unknown: a glyph
    /// that is drawn from colour layers or a bitmap, or unreadable data.
    /// The outlines of `glyphs` (id, x, y in px, y down) at `size` px,
    /// in the run's coordinates, as path commands for `sink`. Glyphs
    /// without an outline (colour or bitmap glyphs) are skipped.
    pub fn glyph_outlines(
        &self,
        size: f32,
        glyphs: impl IntoIterator<Item = (u32, f32, f32)>,
        sink: &mut dyn FnMut(OutlineCommand),
    ) {
        use skrifa::outline::{DrawSettings, OutlinePen};
        struct Pen<'a> {
            x: f32,
            y: f32,
            sink: &'a mut dyn FnMut(OutlineCommand),
        }
        impl OutlinePen for Pen<'_> {
            fn move_to(&mut self, x: f32, y: f32) {
                (self.sink)(OutlineCommand::MoveTo(self.x + x, self.y - y));
            }
            fn line_to(&mut self, x: f32, y: f32) {
                (self.sink)(OutlineCommand::LineTo(self.x + x, self.y - y));
            }
            fn quad_to(&mut self, cx0: f32, cy0: f32, x: f32, y: f32) {
                (self.sink)(OutlineCommand::QuadTo(
                    self.x + cx0,
                    self.y - cy0,
                    self.x + x,
                    self.y - y,
                ));
            }
            fn curve_to(&mut self, cx0: f32, cy0: f32, cx1: f32, cy1: f32, x: f32, y: f32) {
                (self.sink)(OutlineCommand::CurveTo(
                    self.x + cx0,
                    self.y - cy0,
                    self.x + cx1,
                    self.y - cy1,
                    self.x + x,
                    self.y - y,
                ));
            }
            fn close(&mut self) {
                (self.sink)(OutlineCommand::Close);
            }
        }
        let Ok(font) = skrifa::FontRef::from_index(self.0.blob.as_ref(), self.0.index) else {
            return;
        };
        let coords: Vec<NormalizedCoord> = self
            .0
            .coords
            .iter()
            .map(|&c| NormalizedCoord::from_bits(c))
            .collect();
        let location = LocationRef::new(&coords);
        let outlines = font.outline_glyphs();
        for (id, x, y) in glyphs {
            let Some(outline) = outlines.get(skrifa::GlyphId::new(id)) else {
                continue;
            };
            let mut pen = Pen {
                x,
                y,
                sink: &mut *sink,
            };
            // An unreadable glyph only loses its own outline.
            let _ = outline.draw(DrawSettings::unhinted(Size::new(size), location), &mut pen);
        }
    }

    pub fn ink_bounds(
        &self,
        size: f32,
        glyphs: impl IntoIterator<Item = (u32, f32, f32)>,
    ) -> Option<Option<[f32; 4]>> {
        use skrifa::outline::{DrawSettings, OutlinePen};
        #[derive(Default)]
        struct Bounds(Option<[f32; 4]>);
        impl Bounds {
            fn add(&mut self, x: f32, y: f32) {
                let b = self.0.get_or_insert([x, y, x, y]);
                b[0] = b[0].min(x);
                b[1] = b[1].min(y);
                b[2] = b[2].max(x);
                b[3] = b[3].max(y);
            }
        }
        impl OutlinePen for Bounds {
            fn move_to(&mut self, x: f32, y: f32) {
                self.add(x, y);
            }
            fn line_to(&mut self, x: f32, y: f32) {
                self.add(x, y);
            }
            fn quad_to(&mut self, cx0: f32, cy0: f32, x: f32, y: f32) {
                self.add(cx0, cy0);
                self.add(x, y);
            }
            fn curve_to(&mut self, cx0: f32, cy0: f32, cx1: f32, cy1: f32, x: f32, y: f32) {
                self.add(cx0, cy0);
                self.add(cx1, cy1);
                self.add(x, y);
            }
            fn close(&mut self) {}
        }
        let font = skrifa::FontRef::from_index(self.0.blob.as_ref(), self.0.index).ok()?;
        let coords: Vec<NormalizedCoord> = self
            .0
            .coords
            .iter()
            .map(|&c| NormalizedCoord::from_bits(c))
            .collect();
        let location = LocationRef::new(&coords);
        let outlines = font.outline_glyphs();
        let colors = font.color_glyphs();
        let bitmaps = font.bitmap_strikes();
        let has_bitmaps = !bitmaps.is_empty();
        let mut all: Option<[f32; 4]> = None;
        for (id, x, y) in glyphs {
            let gid = skrifa::GlyphId::new(id);
            if colors.get(gid).is_some()
                || (has_bitmaps && bitmaps.glyph_for_size(Size::new(size), gid).is_some())
            {
                return None;
            }
            let Some(outline) = outlines.get(gid) else {
                continue;
            };
            let mut pen = Bounds::default();
            outline
                .draw(DrawSettings::unhinted(Size::new(size), location), &mut pen)
                .ok()?;
            let Some(b) = pen.0 else {
                continue;
            };
            // Font units are y up.
            let g = [x + b[0], y - b[3], x + b[2], y - b[1]];
            all = Some(match all {
                None => g,
                Some(a) => [
                    a[0].min(g[0]),
                    a[1].min(g[1]),
                    a[2].max(g[2]),
                    a[3].max(g[3]),
                ],
            });
        }
        Some(all)
    }

    /// Returns `true` if the font maps `c` to a glyph.
    pub fn covers(&self, c: char) -> bool {
        if let Some(r) = &self.0.unicode_range
            && !crate::webfont::range_covers(r, c)
        {
            return false;
        }
        self.0.shaper.charmap().map_unicode(c).is_some()
    }

    pub(crate) fn shaper(&self) -> &harfrust::Font {
        &self.0.shaper
    }

    /// The shaping plan for these segment properties, built once per face
    /// and kept (building one compiles the font's feature lookups, which
    /// costs more than shaping a short text such as a table cell).
    pub(crate) fn shape_plan(
        &self,
        direction: harfrust::Direction,
        script: Option<harfrust::Script>,
        language: Option<&harfrust::Language>,
        features: &[harfrust::Feature],
    ) -> Arc<harfrust::ShapePlan> {
        let key = harfrust::ShapePlanKey::new(&self.0.shaper, script, direction)
            .language(language)
            .features(features);
        let mut plans = self
            .0
            .plans
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(p) = plans.iter().find(|p| key.matches(p)) {
            return p.clone();
        }
        let plan = Arc::new(harfrust::ShapePlan::new(
            &self.0.shaper,
            direction,
            script,
            language,
            features,
        ));
        if plans.len() >= MAX_PLANS {
            plans.remove(0);
        }
        plans.push(plan.clone());
        plan
    }
}

impl PartialEq for Font {
    fn eq(&self, other: &Self) -> bool {
        self.0.id == other.0.id
    }
}

impl Eq for Font {}

impl fmt::Debug for Font {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Font")
            .field("id", &self.0.id)
            .field("family", &self.0.family_name)
            .field("index", &self.0.index)
            .field("coords", &self.0.coords)
            .finish()
    }
}
