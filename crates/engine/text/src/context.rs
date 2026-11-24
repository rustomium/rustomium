//! Font discovery, matching and fallback.

use std::collections::HashMap;
use std::fmt;

use fontique::{
    Attributes, Blob, Collection, CollectionOptions, FallbackKey, FamilyId, FontInfoOverride,
    FontStyle, FontWeight, FontWidth, GenericFamily, QueryFamily, QueryFont, QueryStatus, Script,
    SourceCache,
};

use crate::font::{Font, FontFamily, TextStyle};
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

/// Where fonts come from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FontSource {
    /// Only the bundled font. Rendering is identical on every OS (used for
    /// headless screenshots and golden tests).
    BundledOnly,
    /// System fonts plus the bundled font as the last fallback.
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
    collection: Collection,
    source_cache: SourceCache,
    bundled: FamilyId,
    faces: HashMap<FaceKey, Font>,
    stacks: HashMap<(Vec<FontFamily>, AttrKey), Vec<Font>>,
    fallbacks: HashMap<([u8; 4], Option<String>, AttrKey), Vec<Font>>,
    /// Per-character results of [`FontContext::fallback_for_char`].
    char_fallbacks: HashMap<CharFallbackKey, Option<Font>>,
    next_id: u64,
    web: WebFonts,
    /// Bumped whenever the available fonts change (see [`FontContext::generation`]).
    generation: u64,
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
    /// Registered faces, for unregistering.
    registered: Vec<(FamilyId, FontWidth, FontStyle, FontWeight)>,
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
    /// Creates a context. With [`FontSource::System`] system fonts are
    /// enumerated lazily by the platform backend.
    pub fn new(source: FontSource) -> Self {
        let mut collection = Collection::new(CollectionOptions {
            shared: false,
            system_fonts: source == FontSource::System,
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
            collection,
            source_cache: SourceCache::default(),
            bundled,
            faces: HashMap::new(),
            stacks: HashMap::new(),
            fallbacks: HashMap::new(),
            char_fallbacks: HashMap::new(),
            next_id: 1,
            web: WebFonts::default(),
            generation: 0,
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
        self.generation += 1;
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
        let sfnt = crate::webfont::decode_web_font(data)?;
        self.register_web_sfnt(sfnt, face)
    }

    /// Registers the installed font named `local_name` (a `local()` source)
    /// as a web font face. Returns `false` if no such font is installed.
    pub fn register_local_font(&mut self, local_name: &str, face: &WebFontFace) -> bool {
        if self.source != FontSource::System {
            return false;
        }
        let mut found = None;
        {
            let mut query = self.collection.query(&mut self.source_cache);
            query.set_families([QueryFamily::Named(local_name.trim())]);
            query.set_attributes(Attributes::default());
            query.matches_with(|font| {
                found = Some(font.clone());
                QueryStatus::Stop
            });
        }
        let Some(font) = found else { return false };
        // Collections: only the first face can be re-registered.
        if font.index != 0 {
            return false;
        }
        let matches = self
            .collection
            .family_name(font.family.0)
            .is_some_and(|n| n.eq_ignore_ascii_case(local_name.trim()));
        if !matches {
            return false;
        }
        let data = font.blob.as_ref().to_vec();
        self.register_web_sfnt(data, face).is_ok()
    }

    fn register_web_sfnt(&mut self, sfnt: Vec<u8>, face: &WebFontFace) -> Result<(), WebFontError> {
        let variable_weight = {
            use skrifa::MetadataProvider;
            let font = skrifa::FontRef::from_index(&sfnt, 0)
                .map_err(|_| WebFontError::Malformed("no usable face".into()))?;
            font.axes()
                .iter()
                .any(|a| a.tag() == skrifa::Tag::new(b"wght"))
        };
        let family_key = face.family.trim().to_lowercase();
        if family_key.is_empty() {
            return Err(WebFontError::Malformed("no family name".into()));
        }
        let mut ranges = face.unicode_range.clone();
        ranges.sort_unstable();
        let group_key = (family_key.clone(), ranges.clone());
        let internal = match self.web.groups.get(&group_key) {
            Some(n) => n.clone(),
            None => {
                let list = self.web.families.entry(family_key).or_default();
                let name = format!(
                    "{}\u{2063}wf{}.{}",
                    face.family.trim(),
                    self.web.scope,
                    list.len()
                );
                list.push(name.clone());
                self.web.groups.insert(group_key, name.clone());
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
        let blob = Blob::new(std::sync::Arc::new(sfnt));
        let blob_id = blob.id();
        let registered = self.collection.register_fonts(blob, Some(info));
        let mut any = false;
        for (family, faces) in &registered {
            for f in faces {
                any = true;
                self.web
                    .registered
                    .push((*family, f.width(), f.style(), f.weight()));
            }
        }
        if !any {
            return Err(WebFontError::Malformed("no usable face".into()));
        }
        if !ranges.is_empty() {
            self.web.ranges.insert(blob_id, ranges.into());
        }
        self.stacks.clear();
        self.fallbacks.clear();
        self.char_fallbacks.clear();
        self.generation += 1;
        Ok(())
    }

    /// Unregisters every web font (a new document starts).
    pub fn clear_web_fonts(&mut self) {
        let web = std::mem::take(&mut self.web);
        for (family, width, style, weight) in web.registered {
            self.collection
                .unregister_font(family, width, style, weight);
        }
        self.web.scope = web.scope + 1;
        self.stacks.clear();
        self.fallbacks.clear();
        self.char_fallbacks.clear();
        self.generation += 1;
    }

    /// Whether a web font is registered for the CSS family `family`.
    pub fn has_web_font(&self, family: &str) -> bool {
        self.web
            .families
            .contains_key(&family.trim().to_lowercase())
    }

    /// Names of all known font families (enumerates system fonts if enabled).
    pub fn family_names(&mut self) -> Vec<String> {
        self.collection.family_names().map(str::to_owned).collect()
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
        let mut candidates: Vec<QueryFont> = Vec::new();
        {
            // `@font-face` families shadow installed fonts of the same name.
            let web = &self.web.families;
            let mut query = self.collection.query(&mut self.source_cache);
            let families: Vec<QueryFamily<'_>> = style
                .families
                .iter()
                .flat_map(|f| -> Vec<QueryFamily<'_>> {
                    match f {
                        FontFamily::Named(name) => match web.get(&name.to_lowercase()) {
                            Some(internal) => internal
                                .iter()
                                .map(|n| QueryFamily::Named(n.as_str()))
                                .collect(),
                            None => vec![QueryFamily::Named(name)],
                        },
                        FontFamily::SansSerif => {
                            vec![QueryFamily::Generic(GenericFamily::SansSerif)]
                        }
                        FontFamily::Serif => vec![QueryFamily::Generic(GenericFamily::Serif)],
                        FontFamily::Monospace => {
                            vec![QueryFamily::Generic(GenericFamily::Monospace)]
                        }
                        FontFamily::SystemUi => vec![QueryFamily::Generic(GenericFamily::SystemUi)],
                    }
                })
                .chain(std::iter::once(QueryFamily::Id(self.bundled)))
                .collect();
            query.set_families(families);
            query.set_attributes(attrs.attributes());
            query.matches_with(|font| {
                candidates.push(font.clone());
                QueryStatus::Continue
            });
        }
        let mut fonts = Vec::new();
        for candidate in candidates {
            if let Some(font) = self.load(&candidate, attrs)
                && !fonts.contains(&font)
            {
                fonts.push(font);
            }
        }
        if fonts.is_empty() {
            fonts.push(self.bundled_font(attrs));
        }
        self.stacks.insert(key, fonts.clone());
        fonts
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
        let mut candidates: Vec<QueryFont> = Vec::new();
        if self.source == FontSource::System {
            let lang = language.and_then(|l| fontique::Language::parse(l).ok());
            let mut query = self.collection.query(&mut self.source_cache);
            query.set_families(std::iter::empty::<QueryFamily<'_>>());
            query.set_fallbacks(FallbackKey::new(Script::from_bytes(script), lang.as_ref()));
            query.set_attributes(attrs.attributes());
            query.matches_with(|font| {
                candidates.push(font.clone());
                QueryStatus::Continue
            });
        }
        let mut fonts = Vec::new();
        for candidate in candidates {
            if let Some(font) = self.load(&candidate, attrs)
                && !fonts.contains(&font)
            {
                fonts.push(font);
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
        if self.source != FontSource::System {
            return None;
        }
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
        let cjk = matches!(&own, b"Hani" | b"Bopo" | b"Hira" | b"Kana" | b"Hang")
            || matches!(&script, b"Hani" | b"Hira" | b"Kana" | b"Hang" | b"Bopo");
        if cjk {
            // The platform fallbacks do not always know the language (on
            // Windows the Han fallback is a Japanese font even for `zh`,
            // without Simplified Chinese forms): prefer the families made
            // for it, Simplified Chinese first when it is unknown.
            let lang = language.map(str::to_ascii_lowercase).unwrap_or_default();
            let mut order: Vec<&[&str]> = Vec::new();
            match cjk_language(&lang) {
                Some(l) => order.push(cjk_families(l)),
                None if matches!(&own, b"Hira" | b"Kana") => order.push(cjk_families("ja")),
                None if own == *b"Hang" => order.push(cjk_families("ko")),
                None => {}
            }
            for l in ["zh-hans", "zh-hant", "zh-hk", "ja", "ko"] {
                order.push(cjk_families(l));
            }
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
        for (script, lang) in keys {
            let fonts = self.fallback_fonts(script, lang, style);
            if let Some(f) = fonts.into_iter().find(|f| f.covers(c)) {
                return Some(f);
            }
        }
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
            .and_then(|f| self.load(&f, attrs))
            .expect("the bundled font always loads")
    }

    /// The installed file `candidate` was mapped from (system fonts only).
    fn system_path(&mut self, candidate: &QueryFont) -> Option<std::sync::Arc<std::path::Path>> {
        if self.source != FontSource::System {
            return None;
        }
        let family = self.collection.family(candidate.family.0)?;
        let font = family.fonts().get(candidate.family.1)?;
        match font.source().kind() {
            fontique::SourceKind::Path(path) => Some(path.clone()),
            fontique::SourceKind::Memory(_) => None,
        }
    }

    fn load(&mut self, candidate: &QueryFont, _attrs: AttrKey) -> Option<Font> {
        let synthesis = candidate.synthesis;
        let vars: Vec<(harfrust::Tag, f32)> = synthesis
            .variation_settings()
            .iter()
            .map(|(tag, value)| (harfrust::Tag::from_be_bytes(tag.to_be_bytes()), *value))
            .collect();
        let var_key: Vec<(u32, u32)> = vars
            .iter()
            .map(|(t, v)| (u32::from_be_bytes(t.to_be_bytes()), v.to_bits()))
            .collect();
        let skew = synthesis.skew();
        let key = (
            candidate.blob.id(),
            candidate.index,
            var_key,
            synthesis.embolden(),
            skew.map(|s| s as i8),
        );
        if let Some(font) = self.faces.get(&key) {
            return Some(font.clone());
        }
        let family_name = self
            .collection
            .family_name(candidate.family.0)
            .unwrap_or_default()
            .to_owned();
        let id = self.next_id;
        self.next_id += 1;
        let font = Font::load(
            id,
            candidate.blob.clone(),
            candidate.index,
            family_name,
            &vars,
            synthesis.embolden(),
            skew,
        )?
        .with_unicode_range(self.web.ranges.get(&candidate.blob.id()).cloned())
        .with_system_path(self.system_path(candidate));
        self.faces.insert(key, font.clone());
        Some(font)
    }
}
