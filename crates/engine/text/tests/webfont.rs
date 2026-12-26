//! WOFF/WOFF2 decoding and web font registration (`@font-face`).

use rustomium_text::{
    BUNDLED_FAMILY, FontContext, FontFamily, FontFormat, LoadedFont, TextStyle, WebFontFace,
    decode_web_font,
};

const TTF: &[u8] = include_bytes!("fixtures/ahem-subset.ttf");
const WOFF: &[u8] = include_bytes!("fixtures/ahem-subset.woff");
const WOFF2: &[u8] = include_bytes!("fixtures/ahem-subset.woff2");
const WOFF2_HMTX: &[u8] = include_bytes!("fixtures/ahem-subset-hmtx.woff2");

fn style(family: &str) -> TextStyle {
    TextStyle {
        families: vec![FontFamily::named(family), FontFamily::SansSerif],
        size: 10.0,
        ..TextStyle::default()
    }
}

fn glyph_count(sfnt: &[u8]) -> u16 {
    use skrifa::MetadataProvider;
    let font = skrifa::FontRef::new(sfnt).expect("decoded font parses");
    font.charmap().map('A').expect("maps A");
    font.glyph_metrics(
        skrifa::instance::Size::unscaled(),
        skrifa::instance::LocationRef::default(),
    )
    .advance_width(font.charmap().map('A').expect("A"))
    .expect("advance");
    skrifa::raw::TableProvider::maxp(&font)
        .expect("maxp")
        .num_glyphs()
}

#[test]
fn woff_and_woff2_decode_to_the_same_font() {
    assert_eq!(FontFormat::sniff(WOFF), Some(FontFormat::Woff));
    assert_eq!(FontFormat::sniff(WOFF2), Some(FontFormat::Woff2));
    let expected = glyph_count(TTF);
    for (name, data) in [("woff", WOFF), ("woff2", WOFF2), ("woff2+hmtx", WOFF2_HMTX)] {
        let sfnt = decode_web_font(data).unwrap_or_else(|e| panic!("{name}: {e}"));
        assert_eq!(glyph_count(&sfnt), expected, "{name}");
    }
    // WOFF 1.0 stores tables verbatim (zlib), so it round-trips exactly.
    assert_eq!(decode_web_font(WOFF).expect("woff"), TTF);
}

#[test]
fn truncated_web_fonts_are_rejected_without_panicking() {
    for data in [WOFF, WOFF2, WOFF2_HMTX] {
        for cut in (0..data.len()).step_by(7) {
            let _ = decode_web_font(&data[..cut]);
        }
        let mut flipped = data.to_vec();
        for i in (20..flipped.len()).step_by(13) {
            flipped[i] ^= 0x5a;
        }
        let _ = decode_web_font(&flipped);
    }
}

#[test]
fn fallbacks_of_a_blocking_family_are_laid_out_and_not_drawn() {
    let mut cx = FontContext::bundled_only();
    let text = "AB";
    let before = cx.shape(text, &style("Web Ahem"));
    assert!(before.runs.iter().all(|r| !r.font.is_unseen()));
    let generation = cx.generation();
    assert!(cx.set_unseen_families(vec!["web ahem".into()]));
    assert!(!cx.set_unseen_families(vec!["web ahem".into()]));
    assert_eq!(
        cx.families_changed_since(generation),
        Some(vec!["web ahem".to_owned()])
    );
    let blocked = cx.shape(text, &style("Web Ahem"));
    assert!(blocked.runs.iter().all(|r| r.font.is_unseen()));
    assert_eq!(blocked.width, before.width);
    let other = cx.shape(text, &style("Other"));
    assert!(other.runs.iter().all(|r| !r.font.is_unseen()));
    // A face of the family that is there is drawn; what it lacks is not.
    let mut face = WebFontFace::new("Web Ahem");
    face.unicode_range = vec![(0x41, 0x41)];
    cx.register_web_font(WOFF2, &face).expect("registers");
    let part = cx.shape(text, &style("Web Ahem"));
    let unseen: Vec<bool> = part.runs.iter().map(|r| r.font.is_unseen()).collect();
    assert_eq!(unseen, [false, true]);
    assert!(cx.set_unseen_families(Vec::new()));
    let after = cx.shape(text, &style("Web Ahem"));
    assert!(after.runs.iter().all(|r| !r.font.is_unseen()));
}

#[test]
fn web_fonts_are_used_by_family_and_unicode_range() {
    let mut cx = FontContext::bundled_only();
    let inter = cx.shape("AB", &style("Web Ahem")).width;
    assert_ne!(inter, 20.0);

    cx.register_web_font(WOFF2, &WebFontFace::new("Web Ahem"))
        .expect("registers");
    assert!(cx.has_web_font("web ahem"));
    let shaped = cx.shape("AB", &style("Web Ahem"));
    // Every Ahem glyph is 1em wide.
    assert!((shaped.width - 20.0).abs() < 0.01, "{}", shaped.width);
    assert_ne!(
        cx.resolve(&style("Web Ahem"))[0].family_name(),
        BUNDLED_FAMILY
    );

    // A face limited to uppercase letters: lowercase falls back.
    let mut face = WebFontFace::new("Upper Ahem");
    face.unicode_range = vec![(0x41, 0x5a)];
    cx.register_web_font(WOFF, &face).expect("registers");
    let upper = cx.shape("AA", &style("Upper Ahem")).width;
    let lower = cx.shape("aa", &style("Upper Ahem")).width;
    assert!((upper - 20.0).abs() < 0.01, "{upper}");
    assert!((lower - 20.0).abs() > 0.5, "{lower}");

    // A second document starts without them.
    cx.clear_web_fonts();
    assert!(!cx.has_web_font("Web Ahem"));
    assert!((cx.shape("AB", &style("Web Ahem")).width - inter).abs() < 0.01);

    assert!(
        cx.register_web_font(b"not a font", &WebFontFace::new("X"))
            .is_err()
    );
    assert!(
        cx.register_web_font(WOFF2, &WebFontFace::new("  "))
            .is_err()
    );
}

#[test]
fn face_descriptors_set_variations_and_features() {
    use rustomium_text::{BUNDLED_FONT, FontFeature, FontVariation};
    let mut cx = FontContext::bundled_only();
    let mut plain = WebFontFace::new("Plain");
    plain.weight = Some((100.0, 900.0));
    cx.register_web_font(BUNDLED_FONT, &plain)
        .expect("registers");
    let mut heavy = WebFontFace::new("Heavy");
    heavy.weight = Some((100.0, 900.0));
    heavy.variations = vec![FontVariation::new(b"wght", 900.0)];
    heavy.features = vec![FontFeature::new(b"tnum", 1)];
    cx.register_web_font(BUNDLED_FONT, &heavy)
        .expect("registers");
    let a = cx.shape("Wide words", &style("Plain"));
    let b = cx.shape("Wide words", &style("Heavy"));
    assert!(b.width > a.width, "{} vs {}", b.width, a.width);
    // The element's settings override the descriptor's.
    let light = TextStyle {
        variations: vec![FontVariation::new(b"wght", 400.0)],
        ..style("Heavy")
    };
    let plain_tnum = TextStyle {
        features: vec![FontFeature::new(b"tnum", 1)],
        ..style("Plain")
    };
    assert_eq!(
        cx.shape("Wide words", &light).width,
        cx.shape("Wide words", &plain_tnum).width
    );
    // `tnum` from the descriptor: "1" as wide as "0".
    let one = cx.shape("1", &style("Heavy")).width;
    let zero = cx.shape("0", &style("Heavy")).width;
    assert!((one - zero).abs() < 0.01, "{one} vs {zero}");
}

#[test]
fn the_families_of_registered_web_fonts_are_known() {
    let mut cx = FontContext::bundled_only();
    let start = cx.generation();
    assert_eq!(cx.families_changed_since(start), Some(Vec::new()));
    cx.register_web_font(WOFF2, &WebFontFace::new("Web Ahem"))
        .expect("registers");
    cx.register_web_font(WOFF, &WebFontFace::new(" Other Ahem "))
        .expect("registers");
    let after = cx.generation();
    assert_eq!(
        cx.families_changed_since(start),
        Some(vec!["web ahem".to_owned(), "other ahem".to_owned()])
    );
    assert_eq!(cx.families_changed_since(after), Some(Vec::new()));
    // Clearing them changes other fonts too: unknown.
    cx.clear_web_fonts();
    assert_eq!(cx.families_changed_since(start), None);
    assert_eq!(cx.families_changed_since(after), None);
}

/// A face that is unregistered is not used any more, others of the same
/// attributes still are.
#[test]
fn web_fonts_can_be_unregistered() {
    let mut cx = FontContext::bundled_only();
    let inter = cx.shape("AB", &style("Web Ahem")).width;
    let ahem = LoadedFont::decode(WOFF2).expect("decodes");
    let face = WebFontFace::new("Web Ahem");
    let first = cx.register_loaded_font(&ahem, &face).expect("registers");
    let second = cx.register_loaded_font(&ahem, &face).expect("registers");
    let width = |cx: &mut FontContext| cx.shape("AB", &style("Web Ahem")).width;
    assert!((width(&mut cx) - 20.0).abs() < 0.01);
    let before = cx.generation();
    assert!(cx.unregister_web_font(first));
    assert!(!cx.unregister_web_font(first));
    assert!((width(&mut cx) - 20.0).abs() < 0.01);
    assert_eq!(
        cx.families_changed_since(before),
        Some(vec!["web ahem".to_owned()])
    );
    assert!(cx.unregister_web_font(second));
    assert!(!cx.has_web_font("Web Ahem"));
    assert!((width(&mut cx) - inter).abs() < 0.01);
}
