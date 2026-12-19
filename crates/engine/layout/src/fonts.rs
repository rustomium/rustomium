//! Mapping computed font values to the text crate's font stacks.
//!
//! `font-family` entries are passed through in order. Generic families map to
//! the text crate's generics where it has one (`serif`, `sans-serif`,
//! `monospace`, `system-ui`), which `fontique` resolves to the platform's
//! configured fonts (e.g. Times New Roman / Arial / Consolas on Windows,
//! DejaVu or Noto via fontconfig on Linux, Times / Helvetica / Menlo on
//! macOS). The remaining generics (`cursive`, `fantasy`, `emoji`, `math`,
//! `ui-monospace`) are expanded to well-known family names per OS. The
//! bundled Inter font is always the final fallback (and the only font with
//! [`FontSource::BundledOnly`](rustomium_text::FontSource::BundledOnly)).
//!
//! <https://drafts.csswg.org/css-fonts-4/#generic-font-families>

use rustomium_style::computed::{Font, FontFamily, FontStyle, GenericFamily};
use rustomium_style::font_features::{Caps, Synthesis};
use rustomium_text::{
    FontFamily as TextFamily, FontFeature, FontVariation, FontWeight, SmallCaps, TextStyle,
};

/// Named families tried for generics the text crate has no direct mapping for.
fn generic_names(generic: GenericFamily) -> &'static [&'static str] {
    let windows = cfg!(target_os = "windows");
    let mac = cfg!(target_os = "macos");
    match generic {
        GenericFamily::Cursive => {
            if windows {
                &["Comic Sans MS", "Segoe Script"]
            } else if mac {
                &["Apple Chancery", "Snell Roundhand"]
            } else {
                &["Comic Neue", "URW Chancery L"]
            }
        }
        GenericFamily::Fantasy => {
            if windows {
                &["Impact", "Gabriola"]
            } else if mac {
                &["Papyrus", "Chalkduster"]
            } else {
                &["Impact"]
            }
        }
        GenericFamily::Emoji => {
            if windows {
                &["Segoe UI Emoji"]
            } else if mac {
                &["Apple Color Emoji"]
            } else {
                &["Noto Color Emoji"]
            }
        }
        GenericFamily::Math => {
            if windows {
                &["Cambria Math"]
            } else if mac {
                &["STIX Two Math"]
            } else {
                &["Noto Sans Math", "DejaVu Math TeX Gyre"]
            }
        }
        GenericFamily::UiMonospace => {
            if windows {
                &["Cascadia Mono", "Consolas"]
            } else if mac {
                &["SF Mono", "Menlo"]
            } else {
                &["DejaVu Sans Mono"]
            }
        }
        GenericFamily::Serif
        | GenericFamily::SansSerif
        | GenericFamily::Monospace
        | GenericFamily::SystemUi => &[],
    }
}

/// Whether text in `font` may use a face of one of `families` (CSS
/// family names, lowercase): whether its `font-family` names one, also
/// through the named candidates of a generic family.
pub(crate) fn font_uses_family(font: &Font, families: &[String]) -> bool {
    let named = |name: &str| families.iter().any(|f| f.eq_ignore_ascii_case(name.trim()));
    font.family.iter().any(|family| match family {
        FontFamily::Named(name) => named(name),
        FontFamily::Generic(g) => generic_names(*g).iter().any(|n| named(n)),
    })
}

/// Builds the text crate's style for a computed `Font`.
pub fn text_style(font: &Font) -> TextStyle {
    let mut families = Vec::with_capacity(font.family.len() + 1);
    for family in font.family.iter() {
        match family {
            FontFamily::Named(name) => families.push(TextFamily::Named(name.clone())),
            FontFamily::Generic(g) => {
                for name in generic_names(*g) {
                    families.push(TextFamily::named(name));
                }
                match g {
                    GenericFamily::Serif => families.push(TextFamily::Serif),
                    GenericFamily::SansSerif => families.push(TextFamily::SansSerif),
                    GenericFamily::Monospace | GenericFamily::UiMonospace => {
                        families.push(TextFamily::Monospace);
                    }
                    GenericFamily::SystemUi => families.push(TextFamily::SystemUi),
                    // Fall back to sans-serif after the named candidates.
                    _ => families.push(TextFamily::SansSerif),
                }
            }
        }
    }
    if families.is_empty() {
        families.push(TextFamily::Serif);
    }
    let size = if font.size.is_finite() {
        font.size.clamp(0.0, 10_000.0)
    } else {
        16.0
    };
    let f = &font.features;
    let features = f
        .shaping_features()
        .into_iter()
        .map(|(tag, value)| FontFeature { tag, value })
        .collect();
    // `font-stretch` selects the width axis of a variable face (CSS Fonts
    // 4 §7.2: before `font-variation-settings`, which overrides it).
    let mut variations = Vec::with_capacity(f.variation_settings.len() + 1);
    if font.stretch != 100.0 && font.stretch.is_finite() {
        variations.push(FontVariation::new(b"wdth", font.stretch));
    }
    variations.extend(
        f.variation_settings
            .iter()
            .map(|&(tag, value)| FontVariation { tag, value }),
    );
    TextStyle {
        families,
        size,
        weight: FontWeight(font.weight.clamp(1.0, 1000.0)),
        italic: !matches!(font.style, FontStyle::Normal),
        language: None,
        features,
        variations,
        optical_sizing: f.optical_sizing,
        optical_size: None,
        synthesize_bold: f.synthesis[0] != Synthesis::None,
        // `oblique-only`: an italic face is not faked from an upright one.
        synthesize_italic: match f.synthesis[1] {
            Synthesis::Auto => true,
            Synthesis::None => false,
            Synthesis::ObliqueOnly => matches!(font.style, FontStyle::Oblique(_)),
        },
        small_caps: match (f.caps, f.synthesis[2]) {
            (_, Synthesis::None) => SmallCaps::None,
            (Caps::SmallCaps | Caps::PetiteCaps, _) => SmallCaps::Lowercase,
            (Caps::AllSmallCaps | Caps::AllPetiteCaps, _) => SmallCaps::All,
            _ => SmallCaps::None,
        },
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;

    #[test]
    fn generic_cursive_expands_to_names_then_sans() {
        let font = Font {
            family: Arc::from([FontFamily::Generic(GenericFamily::Cursive)]),
            size: 12.0,
            weight: 700.0,
            style: FontStyle::Italic,
            stretch: 100.0,
            features: rustomium_style::font_features::initial(),
        };
        let ts = text_style(&font);
        assert!(matches!(ts.families.last(), Some(TextFamily::SansSerif)));
        assert!(ts.families.len() >= 2);
        assert!(ts.italic);
        assert_eq!(ts.weight, FontWeight(700.0));
    }
}
