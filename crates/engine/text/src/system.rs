//! Installed (system) fonts behind a provider.
//!
//! A [`FontContext`](crate::FontContext) with system fonts never enumerates
//! font directories or calls platform font APIs itself: it asks a
//! [`SystemFontProvider`] by descriptor ([`FontRequest`]: a family at some
//! weight/style/stretch, the fallback faces of a script and language, the
//! family names) and receives [`SystemFaceRef`]s naming font files by a
//! content key, whose data it gets from [`SystemFontProvider::file`].
//!
//! [`LocalSystemFonts`] is the implementation over the platform's fonts
//! (fontique: DirectWrite on Windows, CoreText on macOS, fontconfig on
//! Linux). It is the font service of the browser process (renderer
//! processes reach it over IPC, see `rustomium-renderer`'s `fonts`
//! module) and the provider of every system-font context in that process
//! (`--single-process` renderers, the browser UI, tests).
//!
//! Files are keyed by [`content_key`]; [`shared_system_font`] looks one up
//! by key (the browser decodes renderer display lists that name system
//! font files instead of carrying their data).

use std::collections::HashMap;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::path::Path;
use std::sync::{Arc, Mutex, OnceLock, PoisonError};

use fontique::{
    Attributes, Blob, Collection, CollectionOptions, FallbackKey, FontStyle, FontWeight, FontWidth,
    GenericFamily, QueryFamily, QueryFont, QueryStatus, Script, SourceCache,
};
use serde::{Deserialize, Serialize};

/// A generic family the platform resolves to installed families.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum GenericSystemFamily {
    /// `sans-serif`.
    SansSerif,
    /// `serif`.
    Serif,
    /// `monospace`.
    Monospace,
    /// `system-ui`.
    SystemUi,
}

impl GenericSystemFamily {
    pub(crate) fn fontique(self) -> GenericFamily {
        match self {
            Self::SansSerif => GenericFamily::SansSerif,
            Self::Serif => GenericFamily::Serif,
            Self::Monospace => GenericFamily::Monospace,
            Self::SystemUi => GenericFamily::SystemUi,
        }
    }
}

/// A family to look up among the installed fonts.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum SystemFamily {
    /// A family name (matched case-insensitively).
    Named(String),
    /// A generic family.
    Generic(GenericSystemFamily),
}

/// Requested face attributes (CSS `font-weight`, `font-style`,
/// `font-stretch`).
#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
pub struct FaceAttributes {
    /// Weight, 1–1000 (400 normal, 700 bold).
    pub weight: f32,
    /// Italic (or oblique) requested.
    pub italic: bool,
    /// Width as a percentage, 50–200 (100 normal).
    pub stretch: f32,
}

impl Default for FaceAttributes {
    fn default() -> Self {
        Self {
            weight: 400.0,
            italic: false,
            stretch: 100.0,
        }
    }
}

impl PartialEq for FaceAttributes {
    fn eq(&self, other: &Self) -> bool {
        self.weight.to_bits() == other.weight.to_bits()
            && self.italic == other.italic
            && self.stretch.to_bits() == other.stretch.to_bits()
    }
}

impl Eq for FaceAttributes {}

impl Hash for FaceAttributes {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.weight.to_bits().hash(state);
        self.italic.hash(state);
        self.stretch.to_bits().hash(state);
    }
}

impl FaceAttributes {
    /// The attributes with finite values in their CSS ranges.
    pub fn sanitized(self) -> Self {
        let fix = |v: f32, lo: f32, hi: f32, default: f32| {
            if v.is_finite() {
                v.clamp(lo, hi)
            } else {
                default
            }
        };
        Self {
            weight: fix(self.weight, 1.0, 1000.0, 400.0),
            italic: self.italic,
            stretch: fix(self.stretch, 50.0, 200.0, 100.0),
        }
    }

    fn fontique(self) -> Attributes {
        let a = self.sanitized();
        Attributes::new(
            FontWidth::from_percentage(a.stretch),
            if a.italic {
                FontStyle::Italic
            } else {
                FontStyle::Normal
            },
            FontWeight::new(a.weight),
        )
    }
}

/// A question for a [`SystemFontProvider`].
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum FontRequest {
    /// The faces of `family` that best match `attributes` (usually one).
    /// Answered with [`FontAnswer::Faces`] (empty: not installed).
    Family {
        /// The family.
        family: SystemFamily,
        /// The attributes.
        attributes: FaceAttributes,
    },
    /// The platform's fallback faces for a script (ISO 15924 tag such as
    /// `*b"Arab"`) and optional BCP 47 language, best first. Answered with
    /// [`FontAnswer::Faces`].
    Fallback {
        /// The script.
        script: [u8; 4],
        /// The language.
        language: Option<String>,
        /// The attributes.
        attributes: FaceAttributes,
    },
    /// The names of all installed families. Answered with
    /// [`FontAnswer::FamilyNames`].
    FamilyNames,
}

/// A face of an installed font file.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SystemFaceRef {
    /// The file's content key (see [`content_key`]); its data comes from
    /// [`SystemFontProvider::file`].
    pub file: u64,
    /// Face index within the file (collections).
    pub index: u32,
    /// The family name the platform reports.
    pub family: String,
    /// Variation settings selecting the requested instance
    /// (`wght`, `wdth`, `slnt`/`ital`).
    pub variations: Vec<([u8; 4], f32)>,
    /// Synthesize bold.
    pub embolden: bool,
    /// Synthesize oblique with this skew angle in degrees.
    pub skew: Option<f32>,
}

/// The answer to one [`FontRequest`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum FontAnswer {
    /// Faces, best first.
    Faces(Vec<SystemFaceRef>),
    /// Family names.
    FamilyNames(Vec<String>),
}

impl FontAnswer {
    /// The faces of the answer (none for other answers).
    pub fn into_faces(self) -> Vec<SystemFaceRef> {
        match self {
            Self::Faces(f) => f,
            Self::FamilyNames(_) => Vec::new(),
        }
    }
}

/// Where a [`FontContext`](crate::FontContext) gets installed fonts.
pub trait SystemFontProvider: Send + Sync {
    /// Answers `requests`, in order (one answer per request; a batch is one
    /// round trip for providers in another process).
    fn answer(&self, requests: &[FontRequest]) -> Vec<FontAnswer>;

    /// The data of a file named by an answer (`None` if this provider did
    /// not name it).
    fn file(&self, file: u64) -> Option<Blob<u8>>;
}

/// Bytes hashed at each end of a font file by [`content_key`].
const KEY_SPAN: usize = 64 * 1024;

/// The content key of font data: a hash of its length and of its first
/// and last 64 KiB. Those hold the sfnt header and table directories
/// (every table's offset, length and checksum; for collections the
/// directories of all faces), so different font files get different keys
/// without reading whole files (a CJK font is tens of megabytes).
pub fn content_key(data: &[u8]) -> u64 {
    let mut h = DefaultHasher::new();
    b"rustomium-font-file".hash(&mut h);
    data.len().hash(&mut h);
    let head = &data[..data.len().min(KEY_SPAN)];
    let tail = &data[data.len().saturating_sub(KEY_SPAN)..];
    head.hash(&mut h);
    tail.hash(&mut h);
    h.finish()
}

/// An installed font file the service handed out.
#[derive(Clone)]
pub struct SharedFontFile {
    /// The data (mapped from the file).
    pub blob: Blob<u8>,
    /// The file it was mapped from (`None`: the platform gave the data
    /// only).
    pub path: Option<Arc<Path>>,
}

impl std::fmt::Debug for SharedFontFile {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SharedFontFile")
            .field("len", &self.blob.as_ref().len())
            .field("path", &self.path)
            .finish()
    }
}

/// Answers [`LocalSystemFonts`] keeps before it starts over.
const MAX_CACHED_ANSWERS: usize = 4096;

/// Files named in answers of [`LocalSystemFonts`], by content key.
static SHARED: Mutex<Option<HashMap<u64, SharedFontFile>>> = Mutex::new(None);

/// The installed font file with content key `file`, if the font service of
/// this process named it in an answer.
pub fn shared_system_font(file: u64) -> Option<SharedFontFile> {
    SHARED
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .as_ref()?
        .get(&file)
        .cloned()
}

/// Makes the installed font file with content key `file` known to
/// [`shared_system_font`] in a process that has no font service of its own
/// (the GPU process, which receives the browser's mappings of the files
/// that display lists name).
pub fn register_shared_system_font(file: u64, blob: Blob<u8>) {
    SHARED
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .get_or_insert_with(HashMap::new)
        .insert(file, SharedFontFile { blob, path: None });
}

struct LocalState {
    collection: Collection,
    source_cache: SourceCache,
    /// Blob id -> content key.
    keys: HashMap<u64, u64>,
    answers: HashMap<FontRequest, FontAnswer>,
}

/// The platform's installed fonts (see the module documentation): one per
/// process, [`LocalSystemFonts::get`].
pub struct LocalSystemFonts {
    state: Mutex<Option<LocalState>>,
}

impl std::fmt::Debug for LocalSystemFonts {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("LocalSystemFonts")
    }
}

impl LocalSystemFonts {
    /// The process's instance. The platform's fonts are enumerated on the
    /// first request.
    pub fn get() -> Arc<LocalSystemFonts> {
        static ONE: OnceLock<Arc<LocalSystemFonts>> = OnceLock::new();
        ONE.get_or_init(|| {
            Arc::new(LocalSystemFonts {
                state: Mutex::new(None),
            })
        })
        .clone()
    }

    fn with_state<R>(&self, f: impl FnOnce(&mut LocalState) -> R) -> R {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        let state = state.get_or_insert_with(|| LocalState {
            collection: Collection::new(CollectionOptions {
                shared: false,
                system_fonts: true,
            }),
            source_cache: SourceCache::default(),
            keys: HashMap::new(),
            answers: HashMap::new(),
        });
        f(state)
    }

    /// Answers one request (cached).
    pub fn answer_one(&self, request: &FontRequest) -> FontAnswer {
        self.with_state(|s| {
            if let Some(a) = s.answers.get(request) {
                return a.clone();
            }
            let answer = s.compute(request);
            // Renderers choose the requests: keep the cache bounded.
            if s.answers.len() >= MAX_CACHED_ANSWERS {
                s.answers.clear();
            }
            s.answers.insert(request.clone(), answer.clone());
            answer
        })
    }
}

impl LocalState {
    fn compute(&mut self, request: &FontRequest) -> FontAnswer {
        let mut found: Vec<QueryFont> = Vec::new();
        match request {
            FontRequest::FamilyNames => {
                return FontAnswer::FamilyNames(
                    self.collection.family_names().map(str::to_owned).collect(),
                );
            }
            FontRequest::Family { family, attributes } => {
                let mut query = self.collection.query(&mut self.source_cache);
                match family {
                    SystemFamily::Named(name) => {
                        query.set_families([QueryFamily::Named(name.trim())]);
                    }
                    SystemFamily::Generic(g) => {
                        query.set_families([QueryFamily::Generic(g.fontique())]);
                    }
                }
                query.set_attributes(attributes.fontique());
                query.matches_with(|font| {
                    found.push(font.clone());
                    QueryStatus::Continue
                });
            }
            FontRequest::Fallback {
                script,
                language,
                attributes,
            } => {
                let lang = language
                    .as_deref()
                    .and_then(|l| fontique::Language::parse(l).ok());
                let mut query = self.collection.query(&mut self.source_cache);
                query.set_families(std::iter::empty::<QueryFamily<'_>>());
                query.set_fallbacks(FallbackKey::new(Script::from_bytes(*script), lang.as_ref()));
                query.set_attributes(attributes.fontique());
                query.matches_with(|font| {
                    found.push(font.clone());
                    QueryStatus::Continue
                });
            }
        }
        let mut faces: Vec<SystemFaceRef> = Vec::new();
        for font in &found {
            let face = self.face_ref(font);
            if !faces.contains(&face) {
                faces.push(face);
            }
        }
        FontAnswer::Faces(faces)
    }

    fn face_ref(&mut self, font: &QueryFont) -> SystemFaceRef {
        let blob_id = font.blob.id();
        let file = match self.keys.get(&blob_id) {
            Some(&k) => k,
            None => {
                let key = content_key(font.blob.as_ref());
                let path = self
                    .collection
                    .family(font.family.0)
                    .and_then(|f| f.fonts().get(font.family.1).cloned())
                    .and_then(|f| match f.source().kind() {
                        fontique::SourceKind::Path(p) => Some(p.clone()),
                        fontique::SourceKind::Memory(_) => None,
                    });
                SHARED
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .get_or_insert_with(HashMap::new)
                    .entry(key)
                    .or_insert_with(|| SharedFontFile {
                        blob: font.blob.clone(),
                        path,
                    });
                self.keys.insert(blob_id, key);
                key
            }
        };
        let synthesis = font.synthesis;
        SystemFaceRef {
            file,
            index: font.index,
            family: self
                .collection
                .family_name(font.family.0)
                .unwrap_or_default()
                .to_owned(),
            variations: synthesis
                .variation_settings()
                .iter()
                .map(|(tag, v)| (tag.to_be_bytes(), *v))
                .collect(),
            embolden: synthesis.embolden(),
            skew: synthesis.skew(),
        }
    }
}

impl SystemFontProvider for LocalSystemFonts {
    fn answer(&self, requests: &[FontRequest]) -> Vec<FontAnswer> {
        requests.iter().map(|r| self.answer_one(r)).collect()
    }

    fn file(&self, file: u64) -> Option<Blob<u8>> {
        shared_system_font(file).map(|f| f.blob)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn content_keys_depend_on_both_ends_and_the_length() {
        let a = vec![1u8; 200_000];
        let mut b = a.clone();
        b[199_999] = 2;
        let mut c = a.clone();
        c.push(1);
        assert_eq!(content_key(&a), content_key(&a.clone()));
        assert_ne!(content_key(&a), content_key(&b));
        assert_ne!(content_key(&a), content_key(&c));
        assert_ne!(content_key(&[]), content_key(&[0]));
    }

    #[test]
    fn attributes_are_sanitized() {
        let a = FaceAttributes {
            weight: f32::NAN,
            italic: true,
            stretch: 1000.0,
        }
        .sanitized();
        assert_eq!(a.weight, 400.0);
        assert_eq!(a.stretch, 200.0);
        assert!(a.italic);
    }
}
