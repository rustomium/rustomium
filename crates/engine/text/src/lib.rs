//! Fonts, shaping, bidi and line breaking.
//!
//! - [`FontContext`] matches font stacks and finds per-script fallbacks over
//!   installed fonts (asked of a [`SystemFontProvider`]: in a renderer
//!   process the browser's font service, elsewhere [`LocalSystemFonts`] over
//!   `fontique`), plus the bundled [Inter](BUNDLED_FAMILY) font used as the
//!   last fallback and as the only font in deterministic/headless mode. Fonts can be added at runtime with
//!   [`FontContext::register_font`] (e.g. test fonts or `@font-face` data).
//! - [`FontContext::shape`] itemizes a line by bidi level, script and font
//!   coverage and shapes each item with HarfRust, producing a [`ShapedText`]
//!   with glyph runs, advances and cluster extents (for carets and hit tests).
//! - [`segment`] exposes grapheme/word/line-break segmentation (ICU4X) and
//!   [`bidi`] the UAX #9 primitives.
//! - [`FontContext::break_lines`] is a greedy line breaker for UI text.
//!
//! Glyph rasterization is done by the renderer (`rustomium-gfx`, via Vello),
//! which receives the font [`Blob`], face index, variation coordinates and
//! glyph positions.

#![forbid(unsafe_code)]

pub mod bidi;
mod context;
mod font;
mod lines;
pub mod segment;
mod shape;
pub mod system;
pub mod webfont;
mod words;

pub use context::{
    BUNDLED_FAMILY, BUNDLED_FONT, FontContext, FontRegistrationError, FontSource, KeptWebFonts,
    LoadedFont, common_font_requests,
};
pub use font::{
    Blob, Font, FontFamily, FontFeature, FontMetrics, FontVariation, FontWeight, OutlineCommand,
    SmallCaps, TextStyle,
};
pub use lines::Line;
pub use shape::{ClusterExtent, ShapedGlyph, ShapedRun, ShapedText};
pub use system::{
    FaceAttributes, FontAnswer, FontRequest, GenericSystemFamily, LocalSystemFonts, SharedFontFile,
    SystemFaceRef, SystemFamily, SystemFontProvider, content_key, register_shared_system_font,
    shared_system_font,
};
pub use webfont::{FontFormat, WebFontError, WebFontFace, decode_web_font};
