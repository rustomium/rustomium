//! Font discovery, matching and fallback.

use std::collections::HashMap;
use std::fmt;

use std::sync::Arc;

use fontique::{
    Attributes, Blob, Collection, CollectionOptions, FamilyId, FontInfoOverride, FontStyle,
    FontWeight, FontWidth, GenericFamily, QueryFamily, QueryFont, QueryStatus, SourceCache,
};

use crate::font::{Font, FontFamily, TextStyle};
use crate::system::{
    FaceAttributes, FontAnswer, FontRequest, GenericSystemFamily, LocalSystemFonts, SystemFaceRef,
    SystemFamily, SystemFontProvider,
};
use crate::webfont::{WebFontError, WebFontFace};

/// Family name of the bundled fallback font.
pub const BUNDLED_FAMILY: &str = "Inter Variable";

/// The bundled fallback font (Inter, variable, SIL OFL 1.1).
///
/// See `resources/fonts/inter/OFL.txt`.
pub static BUNDLED_FONT: &[u8] =
    include_bytes!("../../../../resources/fonts/inter/InterVariable.ttf");

const ALL_GENERICS: [GenericFamily; 5] = [
    GenericFamily::SansSerif,
    GenericFamily::Serif,
    GenericFamily::Monospace,
    GenericFamily::SystemUi,
    GenericFamily::UiSansSerif,
];

/// Installed families with broad coverage, tried for characters that no
/// script fallback covers (Windows, macOS, then common Linux families).
const LAST_RESORT_FAMILIES: &[&str] = &[
    "Microsoft YaHei",
    "Microsoft JhengHei",
    "Yu Gothic",
    "Malgun Gothic",
    "SimSun",
    "SimSun-ExtB",
    "Segoe UI Emoji",
    "Segoe UI Symbol",
    "Segoe UI Historic",
    "Nirmala UI",
    "Ebrima",
    "Gadugi",
    "Leelawadee UI",
    "Arial Unicode MS",
    "PingFang SC",
    "Hiragino Sans",
    "Apple SD Gothic Neo",
    "Apple Color Emoji",
    "Apple Symbols",
    "Noto Sans CJK SC",
    "Noto Sans CJK TC",
    "Noto Sans CJK JP",
    "Noto Sans CJK KR",
    "Noto Serif CJK SC",
    "WenQuanYi Micro Hei",
    "Droid Sans Fallback",
    "Noto Color Emoji",
    "Noto Emoji",
    "Noto Sans Symbols",
    "Noto Sans Symbols2",
    "Noto Sans",
    "DejaVu Sans",
    "FreeSans",
];

/// The CJK writing system of a (lower-case) BCP 47 tag: `zh-hans`,
/// `zh-hant`, `zh-hk`, `ja` or `ko`.
fn cjk_language(lang: &str) -> Option<&'static str> {
    let mut parts = lang.split(['-', '_']);
    match parts.next()? {
        "ja" => Some("ja"),
        "ko" => Some("ko"),
        "zh" | "cmn" | "yue" | "wuu" | "hak" | "nan" => {
            let rest: Vec<&str> = parts.collect();
            if rest.contains(&"hant") || rest.contains(&"tw") || rest.contains(&"mo") {
                Some("zh-hant")
            } else if rest.contains(&"hk") || lang.starts_with("yue") {
                Some("zh-hk")
            } else {
                Some("zh-hans")
            }
        }
        _ => None,
    }
}

/// Installed families for a CJK writing system (Windows, macOS, Linux).
fn cjk_families(lang: &str) -> &'static [&'static str] {
    match lang {
        "zh-hant" => &[
            "Microsoft JhengHei UI",
            "Microsoft JhengHei",
            "PingFang TC",
            "Noto Sans CJK TC",
            "Noto Sans TC",
            "Source Han Sans TC",
        ],
        "zh-hk" => &[
            "Microsoft JhengHei UI",
            "Microsoft JhengHei",
            "PingFang HK",
            "Noto Sans CJK HK",
            "Noto Sans HK",
            "Noto Sans CJK TC",
        ],
        "ja" => &[
            "Yu Gothic UI",
            "Yu Gothic",
            "Meiryo",
            "Hiragino Sans",
            "Noto Sans CJK JP",
            "Noto Sans JP",
            "Source Han Sans JP",
        ],
        "ko" => &[
            "Malgun Gothic",
            "Apple SD Gothic Neo",
            "Noto Sans CJK KR",
            "Noto Sans KR",
            "Source Han Sans KR",
            "NanumGothic",
        ],
        _ => &[
            "Microsoft YaHei UI",
            "Microsoft YaHei",
            "PingFang SC",
            "Noto Sans CJK SC",
            "Noto Sans SC",
            "Source Han Sans SC",
            "WenQuanYi Micro Hei",
            "Droid Sans Fallback",
        ],
    }
}

/// Scripts whose fallback faces [`common_font_requests`] includes (the
/// most used writing systems, emoji and symbols).
const COMMON_FALLBACK_SCRIPTS: &[&[u8; 4]] = &[
    b"Latn", b"Grek", b"Cyrl", b"Arab", b"Hebr", b"Hani", b"Hira", b"Kana", b"Hang", b"Deva",
    b"Beng", b"Thai", b"Zsye", b"Zsym",
];

/// What a [`FontContext`] over a [`SystemFontProvider`] in another process
/// is likely to ask first, at normal weight and style: the generic families
/// (also bold and italic), the fallbacks of common scripts and of each CJK
/// language, and the named families the per-character fallback search
/// tries (CJK and last-resort families). A renderer asks these in one
/// batch while it loads its first document, and the browser's font service
/// computes them ahead of the first renderer, instead of one round trip
/// per new script or stack during layout.
pub fn common_font_requests() -> Vec<FontRequest> {
    let normal = FaceAttributes::default();
    let mut out: Vec<FontRequest> = Vec::new();
    for g in [
        GenericSystemFamily::SansSerif,
        GenericSystemFamily::Serif,
        GenericSystemFamily::Monospace,
        GenericSystemFamily::SystemUi,
    ] {
        out.extend(sibling_requests(&FontRequest::Family {
            family: SystemFamily::Generic(g),
            attributes: normal,
        }));
    }
    let fallback = |script: [u8; 4], language: Option<&str>| FontRequest::Fallback {
        script,
        language: language.map(str::to_owned),
        attributes: normal,
    };
    out.extend(COMMON_FALLBACK_SCRIPTS.iter().map(|s| fallback(**s, None)));
    for lang in ["zh-Hans", "zh-Hant", "zh-HK", "ja", "ko"] {
        out.push(fallback(*b"Hani", Some(lang)));
    }
    out.push(fallback(*b"Hira", Some("ja")));
    out.push(fallback(*b"Hang", Some("ko")));
    let mut names: Vec<&str> = Vec::new();
    for l in ["zh-hans", "zh-hant", "zh-hk", "ja", "ko"] {
        names.extend(cjk_families(l));
    }
    names.extend(LAST_RESORT_FAMILIES);
    for name in names {
        let r = FontRequest::Family {
            family: SystemFamily::Named(name.to_owned()),
            attributes: normal,
        };
        if !out.contains(&r) {
            out.push(r);
        }
    }
    out
}

/// Where fonts come from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FontSource {
    /// Only the bundled font. Rendering is identical on every OS (used for
    /// headless screenshots and golden tests).
    BundledOnly,
    /// System fonts (from a [`SystemFontProvider`]) plus the bundled font
    /// as the last fallback.
    System,
}

/// Why [`FontContext::register_font`] rejected font data.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum FontRegistrationError {
    /// The data is empty.
    Empty,
    /// The data is not a TrueType/OpenType font or collection with usable faces.
    Invalid,
}

impl fmt::Display for FontRegistrationError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Empty => "font data is empty",
            Self::Invalid => "font data contains no usable TrueType/OpenType face",
        })
    }
}

impl std::error::Error for FontRegistrationError {}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct AttrKey {
    weight_bits: u32,
    italic: bool,
}

impl AttrKey {
    fn new(style: &TextStyle) -> Self {
        Self {
            weight_bits: style.weight.0.to_bits(),
            italic: style.italic,
        }
    }

    fn attributes(self) -> Attributes {
        Attributes::new(
            FontWidth::NORMAL,
            if self.italic {
                FontStyle::Italic
            } else {
                FontStyle::Normal
            },
            FontWeight::new(f32::from_bits(self.weight_bits)),
        )
    }

    fn face_attributes(self) -> FaceAttributes {
        FaceAttributes {
            weight: f32::from_bits(self.weight_bits),
            italic: self.italic,
            stretch: 100.0,
        }
    }

    fn family_request(self, family: SystemFamily) -> FontRequest {
        FontRequest::Family {
            family,
            attributes: self.face_attributes(),
        }
    }
}

/// A family of the context's own collection (registered, web and bundled
/// fonts; the generics only map to the bundled font).
enum LocalFamily {
    Named(String),
    Generic(GenericFamily),
    Id(FamilyId),
}

/// One entry of a resolved font stack.
enum Pick {
    Local(LocalFamily),
    System(FontRequest),
}

/// The requests for `request`'s family at weights 400 and 700, upright
/// and italic.
fn sibling_requests(request: &FontRequest) -> Vec<FontRequest> {
    let FontRequest::Family { family, attributes } = request else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for weight in [400.0, 700.0] {
        for italic in [false, true] {
            let attributes = FaceAttributes {
                weight,
                italic,
                stretch: attributes.stretch,
            };
            out.push(FontRequest::Family {
                family: family.clone(),
                attributes,
            });
        }
    }
    out
}

fn generic_of(family: &FontFamily) -> Option<GenericSystemFamily> {
    match family {
        FontFamily::Named(_) => None,
        FontFamily::SansSerif => Some(GenericSystemFamily::SansSerif),
        FontFamily::Serif => Some(GenericSystemFamily::Serif),
        FontFamily::Monospace => Some(GenericSystemFamily::Monospace),
        FontFamily::SystemUi => Some(GenericSystemFamily::SystemUi),
    }
}

/// Cache key of [`FontContext::fallback_for_char`]: character, resolved
/// script, language, attributes.
type CharFallbackKey = (char, [u8; 4], Option<String>, AttrKey);

/// Cache key of a loaded face: blob id, index, variation settings, embolden, skew.
type FaceKey = (u64, u32, Vec<(u32, u32)>, bool, Option<i8>);

/// Owns the font collection and caches loaded faces.
///
/// One per thread that shapes text (it is not `Sync`).
pub struct FontContext {
    source: FontSource,
    /// Installed fonts (`None`: [`FontSource::BundledOnly`]).
    provider: Option<Arc<dyn SystemFontProvider>>,
    /// The provider's answers.
    system_answers: HashMap<FontRequest, Vec<SystemFaceRef>>,
    collection: Collection,
    source_cache: SourceCache,
    bundled: FamilyId,
    faces: HashMap<FaceKey, Font>,
    /// The faces that take the place of others and are not drawn, by the id
    /// of the other (see [`FontContext::set_unseen_families`]).
    unseen_faces: HashMap<u64, Font>,
    stacks: HashMap<(Vec<FontFamily>, AttrKey), Vec<Font>>,
    fallbacks: HashMap<([u8; 4], Option<String>, AttrKey), Vec<Font>>,
    /// Per-character results of [`FontContext::fallback_for_char`].
    char_fallbacks: HashMap<CharFallbackKey, Option<Font>>,
    next_id: u64,
    web: WebFonts,
    /// Bumped whenever the available fonts change (see [`FontContext::generation`]).
    generation: u64,
    /// The highest generation so far: a document that comes back brings its
    /// own (see [`FontContext::restore_web_fonts`]).
    last_generation: u64,
    /// The highest scope so far, likewise.
    last_scope: u64,
    /// The last generation bumps with the CSS family whose faces changed
    /// (lowercase), or `None` when other fonts did (see
    /// [`FontContext::families_changed_since`]).
    family_changes: std::collections::VecDeque<(u64, Option<String>)>,
    /// Shaped lines (see [`FontContext::shape_with_direction`]).
    pub(crate) shape_cache: crate::shape::ShapeCache,
    /// Shaped words (see [`crate::words`]).
    pub(crate) word_cache: crate::words::WordCache,
}

/// Web fonts registered for the current document (see
/// [`FontContext::register_web_font`]).
#[derive(Default)]
struct WebFonts {
    /// Bumped by [`FontContext::clear_web_fonts`], so internal family names
    /// of earlier documents never match again.
    scope: u64,
    /// CSS family name (lowercase) -> internal family names, one per
    /// distinct `unicode-range` (fontique keeps one face per attributes
    /// within a family).
    families: HashMap<String, Vec<String>>,
    /// `(CSS family, unicode-range)` -> internal family name.
    groups: HashMap<(String, Vec<(u32, u32)>), String>,
    /// `unicode-range` of each registered blob.
    ranges: HashMap<u64, std::sync::Arc<[(u32, u32)]>>,
    /// `font-feature-settings` descriptor of each registered blob.
    features: HashMap<u64, std::sync::Arc<[crate::FontFeature]>>,
    /// `font-variation-settings` descriptor of each registered blob.
    variations: HashMap<u64, Vec<([u8; 4], f32)>>,
    /// Registered faces, for unregistering.
    registered: Vec<RegisteredFace>,
    /// The number of the last registration.
    last: u64,
    /// The families (lowercase) that hide their fallbacks.
    unseen: Vec<String>,
}

/// A registered web font face.
struct RegisteredFace {
    /// Its number (see [`FontContext::unregister_web_font`]).
    number: u64,
    /// The registered blob.
    blob: u64,
    /// Where the collection has it.
    at: (FamilyId, FontWidth, FontStyle, FontWeight),
    data: LoadedFont,
    face: WebFontFace,
}

/// What faces of one internal family share: the CSS family (lowercase) and
/// the sorted `unicode-range`.
fn group_key(face: &WebFontFace) -> (String, Vec<(u32, u32)>) {
    let mut ranges = face.unicode_range.clone();
    ranges.sort_unstable();
    (face.family.trim().to_lowercase(), ranges)
}

/// A decoded web font, shared by the faces registered with it.
#[derive(Clone)]
pub struct LoadedFont(std::sync::Arc<Vec<u8>>);

impl fmt::Debug for LoadedFont {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "LoadedFont({} bytes)", self.0.len())
    }
}

impl LoadedFont {
    /// Decodes `data`: WOFF, WOFF2 or OpenType.
    ///
    /// # Errors
    ///
    /// Returns [`WebFontError`] if the data cannot be decoded or contains no
    /// usable face.
    pub fn decode(data: &[u8]) -> Result<LoadedFont, WebFontError> {
        let sfnt = crate::webfont::decode_web_font(data)?;
        skrifa::FontRef::from_index(&sfnt, 0)
            .map_err(|_| WebFontError::Malformed("no usable face".into()))?;
        Ok(LoadedFont(std::sync::Arc::new(sfnt)))
    }
}

/// The web fonts of a document that may come back (see
/// [`FontContext::keep_web_fonts`]).
pub struct KeptWebFonts {
    web: WebFonts,
    generation: u64,
    family_changes: std::collections::VecDeque<(u64, Option<String>)>,
}

impl fmt::Debug for KeptWebFonts {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("KeptWebFonts")
            .field("faces", &self.web.registered.len())
            .finish_non_exhaustive()
    }
}

impl fmt::Debug for FontContext {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FontContext")
            .field("source", &self.source)
            .field("loaded_faces", &self.faces.len())
            .finish_non_exhaustive()
    }
}

impl FontContext {
    /// Creates a context. With [`FontSource::System`] installed fonts come
    /// from this process's [`LocalSystemFonts`] (the platform's fonts,
    /// enumerated on first use); a renderer process uses
    /// [`FontContext::with_provider`] instead.
    pub fn new(source: FontSource) -> Self {
        let provider: Option<Arc<dyn SystemFontProvider>> = match source {
            FontSource::System => Some(LocalSystemFonts::get()),
            FontSource::BundledOnly => None,
        };
        Self::build(source, provider)
    }

    /// A context whose installed fonts come from `provider` (a renderer
    /// process: the browser's font service), with the bundled font as the
    /// last fallback.
    pub fn with_provider(provider: Arc<dyn SystemFontProvider>) -> Self {
        Self::build(FontSource::System, Some(provider))
    }

    fn build(source: FontSource, provider: Option<Arc<dyn SystemFontProvider>>) -> Self {
        let mut collection = Collection::new(CollectionOptions {
            shared: false,
            system_fonts: false,
        });
        let registered =
            collection.register_fonts(Blob::new(std::sync::Arc::new(BUNDLED_FONT)), None);
        let bundled = registered
            .first()
            .map(|(id, _)| *id)
            .expect("the bundled font is valid");
        if source == FontSource::BundledOnly {
            for generic in ALL_GENERICS {
                collection.set_generic_families(generic, [bundled].into_iter());
            }
        }
        Self {
            source,
            provider,
            system_answers: HashMap::new(),
            collection,
            source_cache: SourceCache::default(),
            bundled,
            faces: HashMap::new(),
            unseen_faces: HashMap::new(),
            stacks: HashMap::new(),
            fallbacks: HashMap::new(),
            char_fallbacks: HashMap::new(),
            next_id: 1,
            web: WebFonts::default(),
            generation: 0,
            last_generation: 0,
            last_scope: 0,
            family_changes: Default::default(),
            shape_cache: Default::default(),
            word_cache: Default::default(),
        }
    }

    /// A context that only uses the bundled font (deterministic rendering).
    pub fn bundled_only() -> Self {
        Self::new(FontSource::BundledOnly)
    }

    /// A context that uses system fonts with the bundled font as last fallback.
    pub fn with_system_fonts() -> Self {
        Self::new(FontSource::System)
    }

    /// Where this context gets fonts from.
    pub fn source(&self) -> FontSource {
        self.source
    }

    /// A counter that changes whenever fonts are registered or removed, so
    /// text shaped before may shape differently now (layout caches compare it).
    pub fn generation(&self) -> u64 {
        self.generation
    }

    /// The CSS font families (lowercase) whose faces were registered since
    /// `generation`: only text whose `font-family` names one of them may
    /// shape differently now (web fonts are not used for fallback).
    /// `None` if that is not known: other fonts changed (installed or test
    /// fonts registered, web fonts cleared) or it was too long ago.
    pub fn families_changed_since(&self, generation: u64) -> Option<Vec<String>> {
        if generation == self.generation {
            return Some(Vec::new());
        }
        // The log must reach back to the bump right after `generation`.
        if self.family_changes.front()?.0 > generation + 1 {
            return None;
        }
        let mut families: Vec<String> = Vec::new();
        for (g, family) in &self.family_changes {
            if *g <= generation {
                continue;
            }
            let family = family.as_ref()?;
            if !families.contains(family) {
                families.push(family.clone());
            }
        }
        Some(families)
    }

    /// Bumps the generation for a change of the faces of `family` (or of
    /// other fonts: `None`).
    fn fonts_changed(&mut self, family: Option<String>) {
        /// Generation bumps remembered.
        const MAX_FAMILY_CHANGES: usize = 64;
        self.last_generation += 1;
        self.generation = self.last_generation;
        if self.family_changes.len() >= MAX_FAMILY_CHANGES {
            self.family_changes.pop_front();
        }
        self.family_changes.push_back((self.generation, family));
    }

    /// Registers the faces in `data` (a TrueType/OpenType font or
    /// collection) so their families can be used by name in font stacks.
    ///
    /// Works with every [`FontSource`], so headless runs can add fonts such
    /// as test fonts without depending on what is installed. Returns the
    /// names of the families that received faces (deduplicated, in order).
    ///
    /// # Errors
    ///
    /// Returns [`FontRegistrationError`] if the data contains no usable face.
    pub fn register_font(
        &mut self,
        data: impl Into<Vec<u8>>,
    ) -> Result<Vec<String>, FontRegistrationError> {
        self.register(data.into(), None)
    }

    /// Registers the faces in `data` under `family` instead of the family
    /// name stored in the font, as for a CSS `@font-face` rule.
    ///
    /// `weight` and `italic` override the face's own attributes when given
    /// (the `font-weight` / `font-style` descriptors).
    ///
    /// # Errors
    ///
    /// Returns [`FontRegistrationError`] if the data contains no usable face.
    pub fn register_font_as(
        &mut self,
        data: impl Into<Vec<u8>>,
        family: &str,
        weight: Option<f32>,
        italic: Option<bool>,
    ) -> Result<Vec<String>, FontRegistrationError> {
        let info = FontInfoOverride {
            family_name: Some(family),
            weight: weight.map(FontWeight::new),
            style: italic.map(|i| {
                if i {
                    FontStyle::Italic
                } else {
                    FontStyle::Normal
                }
            }),
            ..FontInfoOverride::default()
        };
        self.register(data.into(), Some(info))
    }

    fn register(
        &mut self,
        data: Vec<u8>,
        info: Option<FontInfoOverride<'_>>,
    ) -> Result<Vec<String>, FontRegistrationError> {
        if data.is_empty() {
            return Err(FontRegistrationError::Empty);
        }
        // Validate before handing the data to the collection: fontique
        // registers anything with a parsable table directory.
        if skrifa::FontRef::from_index(&data, 0).is_err() {
            return Err(FontRegistrationError::Invalid);
        }
        let registered = self
            .collection
            .register_fonts(Blob::new(std::sync::Arc::new(data)), info);
        let mut names: Vec<String> = Vec::new();
        for (id, faces) in &registered {
            if faces.is_empty() {
                continue;
            }
            if let Some(name) = self.collection.family_name(*id)
                && !names.iter().any(|n| n == name)
            {
                names.push(name.to_owned());
            }
        }
        if names.is_empty() {
            return Err(FontRegistrationError::Invalid);
        }
        // Resolved stacks may now match differently.
        self.stacks.clear();
        self.fallbacks.clear();
        self.char_fallbacks.clear();
        self.fonts_changed(None);
        Ok(names)
    }

    /// Registers a web font face (an `@font-face` rule or a `FontFace`)
    /// for the current document: `data` may be WOFF, WOFF2 or OpenType.
    /// Its family shadows an installed font of the same name, and with a
    /// `unicode-range` the face is only used for the code points in it.
    /// Faces stay registered until [`FontContext::clear_web_fonts`].
    ///
    /// # Errors
    ///
    /// Returns [`WebFontError`] if the data cannot be decoded or contains no
    /// usable face.
    pub fn register_web_font(
        &mut self,
        data: &[u8],
        face: &WebFontFace,
    ) -> Result<(), WebFontError> {
        let font = LoadedFont::decode(data)?;
        self.register_loaded_font(&font, face).map(|_| ())
    }

    /// Registers the installed font named `local_name` (a `local()` source)
    /// as a web font face. Returns `false` if no such font is installed.
    pub fn register_local_font(&mut self, local_name: &str, face: &WebFontFace) -> bool {
        self.load_local_font(local_name)
            .is_some_and(|font| self.register_loaded_font(&font, face).is_ok())
    }

    /// The installed font named `local_name` (a `local()` source), if there
    /// is one.
    pub fn load_local_font(&mut self, local_name: &str) -> Option<LoadedFont> {
        self.provider.as_ref()?;
        let name = local_name.trim();
        let request = AttrKey::new(&TextStyle::default())
            .family_request(SystemFamily::Named(name.to_owned()));
        self.fetch_system(std::slice::from_ref(&request));
        let found = self.system_answers.get(&request)?.first()?.clone();
        // Collections: only the first face can be re-registered.
        if found.index != 0 || !found.family.eq_ignore_ascii_case(name) {
            return None;
        }
        let blob = self.provider.as_ref()?.file(found.file)?;
        let data = blob.as_ref().to_vec();
        skrifa::FontRef::from_index(&data, 0).ok()?;
        Some(LoadedFont(std::sync::Arc::new(data)))
    }

    /// Registers `font` as a web font face, as
    /// [`FontContext::register_web_font`] does. Returns the number of the
    /// registration, for [`FontContext::unregister_web_font`].
    ///
    /// # Errors
    ///
    /// Returns [`WebFontError`] if the face has no family name or the font
    /// no usable face.
    pub fn register_loaded_font(
        &mut self,
        font: &LoadedFont,
        face: &WebFontFace,
    ) -> Result<u64, WebFontError> {
        self.web.last += 1;
        let number = self.web.last;
        self.register_numbered(number, font, face)?;
        Ok(number)
    }

    /// Unregisters the face with this number (see
    /// [`FontContext::register_loaded_font`]) of the current document.
    /// Returns whether there was one.
    pub fn unregister_web_font(&mut self, number: u64) -> bool {
        let (gone, rest): (Vec<_>, Vec<_>) = std::mem::take(&mut self.web.registered)
            .into_iter()
            .partition(|r| r.number == number);
        self.web.registered = rest;
        let Some(face) = gone.first().map(|g| g.face.clone()) else {
            return false;
        };
        // The collection forgets every face with the same attributes: the
        // others come back.
        let mut again: Vec<RegisteredFace> = Vec::new();
        for g in &gone {
            let (family, width, style, weight) = g.at;
            self.collection
                .unregister_font(family, width, style, weight);
            self.forget_blob(g.blob);
            let (same, rest): (Vec<_>, Vec<_>) = std::mem::take(&mut self.web.registered)
                .into_iter()
                .partition(|r| r.at == g.at);
            self.web.registered = rest;
            again.extend(same);
        }
        again.dedup_by_key(|r| r.number);
        for other in again {
            self.forget_blob(other.blob);
            // (It could be registered before.)
            let _ = self.register_numbered(other.number, &other.data, &other.face);
        }
        let key = group_key(&face);
        if !self
            .web
            .registered
            .iter()
            .any(|r| group_key(&r.face) == key)
            && let Some(internal) = self.web.groups.remove(&key)
            && let Some(list) = self.web.families.get_mut(&key.0)
        {
            list.retain(|n| *n != internal);
            if list.is_empty() {
                self.web.families.remove(&key.0);
            }
        }
        self.forget_choices();
        self.fonts_changed(Some(key.0));
        true
    }

    fn forget_blob(&mut self, blob: u64) {
        self.web.ranges.remove(&blob);
        self.web.features.remove(&blob);
        self.web.variations.remove(&blob);
    }

    fn register_numbered(
        &mut self,
        number: u64,
        data: &LoadedFont,
        face: &WebFontFace,
    ) -> Result<(), WebFontError> {
        let variable_weight = {
            use skrifa::MetadataProvider;
            let font = skrifa::FontRef::from_index(&data.0, 0)
                .map_err(|_| WebFontError::Malformed("no usable face".into()))?;
            font.axes()
                .iter()
                .any(|a| a.tag() == skrifa::Tag::new(b"wght"))
        };
        let key = group_key(face);
        let (family_key, ranges) = key.clone();
        if family_key.is_empty() {
            return Err(WebFontError::Malformed("no family name".into()));
        }
        let internal = match self.web.groups.get(&key) {
            Some(n) => n.clone(),
            None => {
                let list = self.web.families.entry(family_key.clone()).or_default();
                let name = format!(
                    "{}\u{2063}wf{}.{}",
                    face.family.trim(),
                    self.web.scope,
                    number
                );
                list.push(name.clone());
                self.web.groups.insert(key, name.clone());
                name
            }
        };
        // A weight range on a variable font keeps the font's own axis.
        let weight = match face.weight {
            Some((a, b)) if (a - b).abs() < f32::EPSILON || !variable_weight => {
                Some(FontWeight::new(a.clamp(1.0, 1000.0)))
            }
            _ => None,
        };
        let info = FontInfoOverride {
            family_name: Some(&internal),
            weight,
            style: face.italic.map(|i| {
                if i {
                    FontStyle::Italic
                } else {
                    FontStyle::Normal
                }
            }),
            width: face
                .stretch
                .map(|p| FontWidth::from_percentage(p.clamp(50.0, 200.0))),
            ..FontInfoOverride::default()
        };
        let blob = Blob::new(data.0.clone());
        let blob_id = blob.id();
        let registered = self.collection.register_fonts(blob, Some(info));
        let mut any = false;
        for (family, faces) in &registered {
            for f in faces {
                any = true;
                self.web.registered.push(RegisteredFace {
                    number,
                    blob: blob_id,
                    at: (*family, f.width(), f.style(), f.weight()),
                    data: data.clone(),
                    face: face.clone(),
                });
            }
        }
        if !any {
            return Err(WebFontError::Malformed("no usable face".into()));
        }
        if !ranges.is_empty() {
            self.web.ranges.insert(blob_id, ranges.into());
        }
        if !face.variations.is_empty() {
            self.web.variations.insert(
                blob_id,
                face.variations.iter().map(|v| (v.tag, v.value)).collect(),
            );
        }
        if !face.features.is_empty() {
            self.web
                .features
                .insert(blob_id, face.features.as_slice().into());
        }
        self.stacks.clear();
        self.fallbacks.clear();
        self.char_fallbacks.clear();
        self.fonts_changed(Some(family_key));
        Ok(())
    }

    /// Unregisters every web font (a new document starts).
    pub fn clear_web_fonts(&mut self) {
        let kept = self.keep_web_fonts();
        self.drop_web_fonts(kept);
    }

    /// Takes the current document's web fonts away, to come back with it
    /// ([`FontContext::restore_web_fonts`]) or go
    /// ([`FontContext::drop_web_fonts`]): a new document starts.
    pub fn keep_web_fonts(&mut self) -> KeptWebFonts {
        let kept = KeptWebFonts {
            web: std::mem::take(&mut self.web),
            generation: self.generation,
            family_changes: std::mem::take(&mut self.family_changes),
        };
        self.last_scope += 1;
        self.web.scope = self.last_scope;
        self.forget_choices();
        self.fonts_changed(None);
        kept
    }

    /// The document that `kept` belongs to is the current one again (the
    /// one before was taken away by [`FontContext::keep_web_fonts`]): what
    /// it laid out is still right.
    pub fn restore_web_fonts(&mut self, kept: KeptWebFonts) {
        self.web = kept.web;
        self.generation = kept.generation;
        self.family_changes = kept.family_changes;
        self.forget_choices();
    }

    /// Unregisters the fonts of a document that does not come back.
    pub fn drop_web_fonts(&mut self, kept: KeptWebFonts) {
        for RegisteredFace { at, .. } in kept.web.registered {
            let (family, width, style, weight) = at;
            self.collection
                .unregister_font(family, width, style, weight);
        }
    }

    fn forget_choices(&mut self) {
        self.stacks.clear();
        self.fallbacks.clear();
        self.char_fallbacks.clear();
    }

    /// The web font families (lowercase) in their block period: text that
    /// would show in a font after one of them in its `font-family` list is
    /// laid out in that font and not drawn ([`Font::is_unseen`], CSS Fonts 4
    /// §4.9.1). Returns whether that changed anything (text in the families
    /// concerned is then to be laid out again, as after a registration).
    pub fn set_unseen_families(&mut self, families: Vec<String>) -> bool {
        let before = std::mem::take(&mut self.web.unseen);
        let changed: Vec<String> = families
            .iter()
            .filter(|f| !before.contains(f))
            .chain(before.iter().filter(|f| !families.contains(f)))
            .cloned()
            .collect();
        if families.is_empty() {
            self.unseen_faces.clear();
        }
        self.web.unseen = families;
        if changed.is_empty() {
            return false;
        }
        self.forget_choices();
        for family in changed {
            self.fonts_changed(Some(family));
        }
        true
    }

    /// Whether the fallbacks of the families of `style` are not drawn.
    pub(crate) fn hides_fallbacks(&self, style: &TextStyle) -> bool {
        !self.web.unseen.is_empty() && style.families.iter().any(|f| self.is_unseen_family(f))
    }

    fn is_unseen_family(&self, family: &FontFamily) -> bool {
        matches!(family, FontFamily::Named(name)
            if self.web.unseen.iter().any(|u| *u == name.trim().to_lowercase()))
    }

    /// The face that lays text out as `font` and is not drawn.
    pub(crate) fn unseen(&mut self, font: &Font) -> Font {
        if font.is_unseen() {
            return font.clone();
        }
        if let Some(f) = self.unseen_faces.get(&font.id()) {
            return f.clone();
        }
        let inner = &font.0;
        let vars: Vec<(harfrust::Tag, f32)> = inner
            .variations
            .iter()
            .map(|(t, v)| (harfrust::Tag::from_be_bytes(*t), *v))
            .collect();
        let id = self.next_id;
        self.next_id += 1;
        let Some(face) = Font::load(
            id,
            inner.blob.clone(),
            inner.index,
            inner.family_name.clone(),
            &vars,
            inner.embolden,
            inner.skew,
        ) else {
            return font.clone();
        };
        let face = face
            .with_system_file(inner.system_file)
            .with_unicode_range(inner.unicode_range.clone())
            .with_face_features(inner.face_features.clone())
            .with_unseen(font.clone());
        self.unseen_faces.insert(font.id(), face.clone());
        face
    }

    /// Whether a web font is registered for the CSS family `family`.
    pub fn has_web_font(&self, family: &str) -> bool {
        self.web
            .families
            .contains_key(&family.trim().to_lowercase())
    }

    /// Names of all known font families (registered and installed ones).
    pub fn family_names(&mut self) -> Vec<String> {
        let mut names: Vec<String> = self.collection.family_names().map(str::to_owned).collect();
        if let Some(provider) = &self.provider {
            for answer in provider.answer(&[FontRequest::FamilyNames]) {
                if let FontAnswer::FamilyNames(list) = answer {
                    for n in list {
                        if !names.iter().any(|m| m.eq_ignore_ascii_case(&n)) {
                            names.push(n);
                        }
                    }
                }
            }
        }
        names
    }

    /// Asks the provider the `requests` it has not answered yet, in one
    /// batch.
    fn fetch_system(&mut self, requests: &[FontRequest]) {
        let Some(provider) = &self.provider else {
            return;
        };
        let mut missing: Vec<FontRequest> = Vec::new();
        for r in requests {
            if !self.system_answers.contains_key(r) && !missing.contains(r) {
                missing.push(r.clone());
            }
        }
        if missing.is_empty() {
            return;
        }
        let mut answers = provider.answer(&missing).into_iter();
        for r in missing {
            // A provider that failed (browser gone) answers nothing: no fonts.
            let faces = answers
                .next()
                .map(FontAnswer::into_faces)
                .unwrap_or_default();
            self.system_answers.insert(r, faces);
        }
    }

    /// Fetches the answers for the installed families `names` (those not
    /// registered in this context) in one batch.
    fn prefetch_families(&mut self, names: &[&str], attrs: AttrKey) {
        if self.provider.is_none() {
            return;
        }
        let requests: Vec<FontRequest> = names
            .iter()
            .filter(|n| self.collection.family_id(n).is_none())
            .map(|n| attrs.family_request(SystemFamily::Named((*n).to_owned())))
            .collect();
        self.fetch_system(&requests);
    }

    /// The faces of a family of this context's own collection.
    fn local_faces(&mut self, family: &LocalFamily, attrs: AttrKey) -> Vec<QueryFont> {
        let mut found: Vec<QueryFont> = Vec::new();
        let mut query = self.collection.query(&mut self.source_cache);
        match family {
            LocalFamily::Named(n) => query.set_families([QueryFamily::Named(n.as_str())]),
            LocalFamily::Generic(g) => query.set_families([QueryFamily::Generic(*g)]),
            LocalFamily::Id(id) => query.set_families([QueryFamily::Id(*id)]),
        }
        query.set_attributes(attrs.attributes());
        query.matches_with(|font| {
            found.push(font.clone());
            QueryStatus::Continue
        });
        found
    }

    /// Resolves the font stack of `style` to loaded faces, in priority order.
    ///
    /// The bundled font is always the last element, so the result is never empty.
    pub fn resolve(&mut self, style: &TextStyle) -> Vec<Font> {
        let attrs = AttrKey::new(style);
        let key = (style.families.clone(), attrs);
        if let Some(fonts) = self.stacks.get(&key) {
            return fonts.clone();
        }
        let system = self.provider.is_some();
        let mut picks: Vec<Pick> = Vec::new();
        // The picks from here on are fallbacks that are not drawn.
        let mut unseen_from = usize::MAX;
        for f in &style.families {
            match (f, generic_of(f)) {
                (FontFamily::Named(name), _) => {
                    // `@font-face` families shadow installed fonts of the
                    // same name, and so do fonts registered in this context.
                    if let Some(internal) = self.web.families.get(&name.to_lowercase()) {
                        picks.extend(
                            internal
                                .iter()
                                .map(|n| Pick::Local(LocalFamily::Named(n.clone()))),
                        );
                    } else if !system || self.collection.family_id(name).is_some() {
                        picks.push(Pick::Local(LocalFamily::Named(name.to_string())));
                    } else {
                        picks.push(Pick::System(
                            attrs.family_request(SystemFamily::Named(name.trim().to_owned())),
                        ));
                    }
                }
                (_, Some(g)) if system => {
                    picks.push(Pick::System(attrs.family_request(SystemFamily::Generic(g))));
                }
                (_, Some(g)) => picks.push(Pick::Local(LocalFamily::Generic(g.fontique()))),
                (_, None) => {}
            }
            if unseen_from == usize::MAX && self.is_unseen_family(f) {
                unseen_from = picks.len();
            }
        }
        picks.push(Pick::Local(LocalFamily::Id(self.bundled)));
        let mut requests: Vec<FontRequest> = picks
            .iter()
            .filter_map(|p| match p {
                Pick::System(r) => Some(r.clone()),
                Pick::Local(_) => None,
            })
            .collect();
        // A page that uses a family usually uses it bold and italic too:
        // ask for those faces in the same round trip.
        let siblings: Vec<FontRequest> = requests
            .iter()
            .filter(|r| !self.system_answers.contains_key(r))
            .flat_map(sibling_requests)
            .collect();
        requests.extend(siblings);
        self.fetch_system(&requests);
        let mut fonts = Vec::new();
        for (i, pick) in picks.iter().enumerate() {
            let mut loaded: Vec<Font> = match pick {
                Pick::Local(family) => {
                    let candidates = self.local_faces(family, attrs);
                    candidates.iter().filter_map(|c| self.load(c)).collect()
                }
                Pick::System(request) => {
                    let faces = self
                        .system_answers
                        .get(request)
                        .cloned()
                        .unwrap_or_default();
                    faces.iter().filter_map(|f| self.load_system(f)).collect()
                }
            };
            if i >= unseen_from {
                for font in &mut loaded {
                    *font = self.unseen(font);
                }
            }
            for font in loaded {
                if !fonts.contains(&font) {
                    fonts.push(font);
                }
            }
        }
        if fonts.is_empty() {
            fonts.push(self.bundled_font(attrs));
        }
        self.stacks.insert(key, fonts.clone());
        fonts
    }

    fn fallback_request(script: [u8; 4], language: Option<&str>, attrs: AttrKey) -> FontRequest {
        FontRequest::Fallback {
            script,
            language: language.map(str::to_owned),
            attributes: attrs.face_attributes(),
        }
    }

    /// Fallback faces for `script` (ISO 15924 tag such as `*b"Arab"`) and an optional language.
    pub fn fallback_fonts(
        &mut self,
        script: [u8; 4],
        language: Option<&str>,
        style: &TextStyle,
    ) -> Vec<Font> {
        let attrs = AttrKey::new(style);
        let key = (script, language.map(str::to_owned), attrs);
        if let Some(fonts) = self.fallbacks.get(&key) {
            return fonts.clone();
        }
        let mut fonts = Vec::new();
        if self.provider.is_some() {
            let request = Self::fallback_request(script, language, attrs);
            self.fetch_system(std::slice::from_ref(&request));
            let faces = self
                .system_answers
                .get(&request)
                .cloned()
                .unwrap_or_default();
            for face in &faces {
                if let Some(font) = self.load_system(face)
                    && !fonts.contains(&font)
                {
                    fonts.push(font);
                }
            }
        }
        self.fallbacks.insert(key, fonts.clone());
        fonts
    }

    /// A fallback face with a glyph for `c`, which the font stack does not
    /// cover. Tries, in order: the fallbacks of `script` (the script `c`
    /// was resolved to, e.g. Latin for punctuation after Latin text) and
    /// `language`; those of `c`'s own script; for Han characters, the
    /// fallbacks of each CJK language (the default Han fallback may be a
    /// Japanese font without Simplified Chinese forms, or the reverse);
    /// the emoji fallbacks; then a few families with broad coverage.
    /// Results are cached per character.
    pub fn fallback_for_char(
        &mut self,
        c: char,
        script: [u8; 4],
        language: Option<&str>,
        style: &TextStyle,
    ) -> Option<Font> {
        self.provider.as_ref()?;
        let attrs = AttrKey::new(style);
        let key = (c, script, language.map(str::to_owned), attrs);
        if let Some(f) = self.char_fallbacks.get(&key) {
            return f.clone();
        }
        let found = self.find_fallback_for_char(c, script, language, style);
        self.char_fallbacks.insert(key, found.clone());
        found
    }

    fn find_fallback_for_char(
        &mut self,
        c: char,
        script: [u8; 4],
        language: Option<&str>,
        style: &TextStyle,
    ) -> Option<Font> {
        let own = harfrust::unicode::script(c as u32).tag().to_be_bytes();
        let attrs = AttrKey::new(style);
        let cjk = matches!(&own, b"Hani" | b"Bopo" | b"Hira" | b"Kana" | b"Hang")
            || matches!(&script, b"Hani" | b"Hira" | b"Kana" | b"Hang" | b"Bopo");
        let mut keys: Vec<([u8; 4], Option<&str>)> = vec![(script, language)];
        if own != script && !matches!(&own, b"Zyyy" | b"Zinh" | b"Zzzz") {
            keys.push((own, language));
        }
        let han = matches!(&own, b"Hani" | b"Bopo")
            || matches!(&script, b"Hani" | b"Hira" | b"Kana" | b"Hang" | b"Bopo");
        if han || matches!(&own, b"Hira" | b"Kana" | b"Hang") {
            for lang in ["zh-Hans", "zh-Hant", "zh-HK", "ja", "ko"] {
                keys.push((*b"Hani", Some(lang)));
            }
            keys.push((*b"Hira", Some("ja")));
            keys.push((*b"Hang", Some("ko")));
        }
        keys.push((*b"Zsye", None));
        keys.push((*b"Zsym", None));
        // Everything this search may ask the provider, in one round trip.
        let mut batch: Vec<FontRequest> = keys
            .iter()
            .map(|(s, l)| Self::fallback_request(*s, *l, attrs))
            .collect();
        let lang = language.map(str::to_ascii_lowercase).unwrap_or_default();
        let mut order: Vec<&[&str]> = Vec::new();
        if cjk {
            match cjk_language(&lang) {
                Some(l) => order.push(cjk_families(l)),
                None if matches!(&own, b"Hira" | b"Kana") => order.push(cjk_families("ja")),
                None if own == *b"Hang" => order.push(cjk_families("ko")),
                None => {}
            }
            for l in ["zh-hans", "zh-hant", "zh-hk", "ja", "ko"] {
                order.push(cjk_families(l));
            }
            for name in order.iter().flat_map(|f| f.iter()) {
                if self.collection.family_id(name).is_none() {
                    batch.push(attrs.family_request(SystemFamily::Named((*name).to_owned())));
                }
            }
        }
        self.fetch_system(&batch);
        if cjk {
            // The platform fallbacks do not always know the language (on
            // Windows the Han fallback is a Japanese font even for `zh`,
            // without Simplified Chinese forms): prefer the families made
            // for it, Simplified Chinese first when it is unknown.
            // Keep the platform's choice first when it covers `c` and the
            // language is unknown (it follows the user's locale).
            if cjk_language(&lang).is_none()
                && let Some(f) = self
                    .fallback_fonts(script, language, style)
                    .into_iter()
                    .find(|f| f.covers(c))
            {
                return Some(f);
            }
            for families in order {
                if let Some(f) = families
                    .iter()
                    .find_map(|name| self.named_face_covering(name, c, style))
                {
                    return Some(f);
                }
            }
        }
        for (script, lang) in keys {
            let fonts = self.fallback_fonts(script, lang, style);
            if let Some(f) = fonts.into_iter().find(|f| f.covers(c)) {
                return Some(f);
            }
        }
        self.prefetch_families(LAST_RESORT_FAMILIES, attrs);
        LAST_RESORT_FAMILIES
            .iter()
            .find_map(|name| self.named_face_covering(name, c, style))
    }

    /// The face of the installed family `name` for `style`, if it covers
    /// `c`.
    fn named_face_covering(&mut self, name: &str, c: char, style: &TextStyle) -> Option<Font> {
        let fonts = self.resolve(&TextStyle {
            families: vec![FontFamily::named(name)],
            ..style.clone()
        });
        // `resolve` always appends the bundled font: only take the named
        // family's face.
        fonts
            .into_iter()
            .find(|f| f.family_name().eq_ignore_ascii_case(name) && f.covers(c))
    }

    /// The bundled font at the weight/style of `style`.
    pub fn bundled(&mut self, style: &TextStyle) -> Font {
        self.bundled_font(AttrKey::new(style))
    }

    fn bundled_font(&mut self, attrs: AttrKey) -> Font {
        let mut found = None;
        {
            let mut query = self.collection.query(&mut self.source_cache);
            query.set_families([QueryFamily::Id(self.bundled)]);
            query.set_attributes(attrs.attributes());
            query.matches_with(|font| {
                found = Some(font.clone());
                QueryStatus::Stop
            });
        }
        found
            .and_then(|f| self.load(&f))
            .expect("the bundled font always loads")
    }

    fn load(&mut self, candidate: &QueryFont) -> Option<Font> {
        let synthesis = candidate.synthesis;
        let mut vars: Vec<([u8; 4], f32)> = synthesis
            .variation_settings()
            .iter()
            .map(|(tag, value)| (tag.to_be_bytes(), *value))
            .collect();
        // A web face's `font-variation-settings` descriptor overrides the
        // axes matched from weight, width and style (CSS Fonts 4 §7.2).
        if let Some(descriptor) = self.web.variations.get(&candidate.blob.id()) {
            for &(tag, value) in descriptor {
                match vars.iter_mut().find(|(t, _)| *t == tag) {
                    Some(v) => v.1 = value,
                    None => vars.push((tag, value)),
                }
            }
        }
        let family_name = self
            .collection
            .family_name(candidate.family.0)
            .unwrap_or_default()
            .to_owned();
        let ranges = self.web.ranges.get(&candidate.blob.id()).cloned();
        self.load_face(
            candidate.blob.clone(),
            candidate.index,
            family_name,
            &vars,
            synthesis.embolden(),
            synthesis.skew(),
            None,
            ranges,
        )
    }

    /// `font` with the variation settings of `style` applied (see
    /// [`TextStyle::variations`] and [`TextStyle::optical_sizing`]) and
    /// without the synthesis it disallows: the face itself when that
    /// changes nothing.
    pub fn varied(&mut self, font: &Font, style: &TextStyle) -> Font {
        if let Some(seen) = &font.0.unseen {
            let varied = self.varied(seen, style);
            return self.unseen(&varied);
        }
        let inner = &font.0;
        let embolden = inner.embolden && style.synthesize_bold;
        let skew = inner.skew.filter(|_| style.synthesize_italic);
        let synthesis_kept = embolden == inner.embolden && skew == inner.skew;
        if synthesis_kept
            && (inner.axes.is_empty() || (style.variations.is_empty() && !style.optical_sizing))
        {
            return font.clone();
        }
        let mut vars = inner.variations.clone();
        let mut set = |tag: [u8; 4], value: f32| {
            if !inner.axes.contains(&tag) || !value.is_finite() {
                return;
            }
            match vars.iter_mut().find(|(t, _)| *t == tag) {
                Some(v) => v.1 = value,
                None => vars.push((tag, value)),
            }
        };
        // The face's `font-variation-settings` descriptor overrides the
        // automatic optical size; the element's property overrides both.
        let descriptor_opsz = self
            .web
            .variations
            .get(&inner.blob.id())
            .is_some_and(|d| d.iter().any(|(t, _)| t == b"opsz"));
        if style.optical_sizing
            && !descriptor_opsz
            && !style.variations.iter().any(|v| v.tag == *b"opsz")
        {
            set(*b"opsz", style.optical_size.unwrap_or(style.size));
        }
        for v in &style.variations {
            set(v.tag, v.value);
        }
        if vars == inner.variations && synthesis_kept {
            return font.clone();
        }
        self.load_face(
            inner.blob.clone(),
            inner.index,
            inner.family_name.clone(),
            &vars,
            embolden,
            skew,
            inner.system_file,
            inner.unicode_range.clone(),
        )
        .unwrap_or_else(|| font.clone())
    }

    /// Loads an installed face named by the provider.
    fn load_system(&mut self, face: &SystemFaceRef) -> Option<Font> {
        let blob = self.provider.as_ref()?.file(face.file)?;
        self.load_face(
            blob,
            face.index,
            face.family.clone(),
            &face.variations,
            face.embolden,
            face.skew,
            Some(face.file),
            None,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn load_face(
        &mut self,
        blob: Blob<u8>,
        index: u32,
        family_name: String,
        variations: &[([u8; 4], f32)],
        embolden: bool,
        skew: Option<f32>,
        system_file: Option<u64>,
        unicode_range: Option<Arc<[(u32, u32)]>>,
    ) -> Option<Font> {
        let var_key: Vec<(u32, u32)> = variations
            .iter()
            .map(|(t, v)| (u32::from_be_bytes(*t), v.to_bits()))
            .collect();
        let key = (blob.id(), index, var_key, embolden, skew.map(|s| s as i8));
        if let Some(font) = self.faces.get(&key) {
            return Some(font.clone());
        }
        let vars: Vec<(harfrust::Tag, f32)> = variations
            .iter()
            .map(|(t, v)| (harfrust::Tag::from_be_bytes(*t), *v))
            .collect();
        let id = self.next_id;
        self.next_id += 1;
        let face_features = self.web.features.get(&blob.id()).cloned();
        let font = Font::load(id, blob, index, family_name, &vars, embolden, skew)?
            .with_system_file(system_file)
            .with_unicode_range(unicode_range)
            .with_face_features(face_features);
        self.faces.insert(key, font.clone());
        Some(font)
    }
}
