//! Shaping, segmentation, bidi and line-breaking tests using the bundled font only,
//! so results are identical on every OS.

use rustomium_text::bidi::{BaseDirection, BidiLevels, visual_order};
use rustomium_text::segment;
use rustomium_text::{
    BUNDLED_FAMILY, FontContext, FontFamily, FontFeature, FontVariation, FontWeight, SmallCaps,
    TextStyle,
};

fn ctx() -> FontContext {
    FontContext::bundled_only()
}

fn style(size: f32) -> TextStyle {
    TextStyle {
        families: vec![FontFamily::SansSerif],
        size,
        ..TextStyle::default()
    }
}

#[test]
fn resolves_to_bundled_font() {
    let mut cx = ctx();
    let fonts = cx.resolve(&style(16.0));
    assert!(!fonts.is_empty());
    assert_eq!(fonts[0].family_name(), BUNDLED_FAMILY);
    // Unknown named families fall through to the bundled font.
    let fonts = cx.resolve(&TextStyle {
        families: vec![FontFamily::named("No Such Family 123")],
        ..style(16.0)
    });
    assert_eq!(fonts[0].family_name(), BUNDLED_FAMILY);
}

#[test]
fn metrics_are_sane() {
    let mut cx = ctx();
    let m = cx.metrics(&style(20.0));
    assert!(m.ascent > 10.0 && m.ascent < 25.0, "{m:?}");
    assert!(m.descent > 2.0 && m.descent < 10.0, "{m:?}");
    assert!(m.x_height > 0.0 && m.x_height < m.cap_height && m.cap_height < m.ascent);
    assert!(m.underline_thickness > 0.0);
}

#[test]
fn shapes_latin_text() {
    let mut cx = ctx();
    let shaped = cx.shape("Hello", &style(16.0));
    assert_eq!(shaped.runs.len(), 1);
    let run = &shaped.runs[0];
    assert_eq!(run.glyphs.len(), 5);
    assert!(!run.is_rtl());
    assert_eq!(&run.script, b"Latn");
    let clusters: Vec<u32> = run.glyphs.iter().map(|g| g.cluster).collect();
    assert_eq!(clusters, vec![0, 1, 2, 3, 4]);
    assert!(run.glyphs.iter().all(|g| g.x_advance > 0.0 && g.id != 0));
    // "Hello" at 16px in Inter is roughly 37px wide.
    assert!(
        shaped.width > 30.0 && shaped.width < 45.0,
        "width {}",
        shaped.width
    );
    // Doubling the size doubles the width.
    let big = cx.shape("Hello", &style(32.0));
    assert!((big.width - 2.0 * shaped.width).abs() < 0.01);
}

#[test]
fn shaping_is_deterministic() {
    let a = ctx().shape("The quick brown fox", &style(13.0));
    let b = ctx().shape("The quick brown fox", &style(13.0));
    let ids = |s: &rustomium_text::ShapedText| -> Vec<(u32, u32)> {
        s.runs
            .iter()
            .flat_map(|r| r.glyphs.iter().map(|g| (g.id, g.x_advance.to_bits())))
            .collect()
    };
    assert_eq!(ids(&a), ids(&b));
}

#[test]
fn variation_settings_select_the_instance() {
    let mut cx = ctx();
    let regular = cx.shape("Wide words", &style(16.0));
    let heavy_style = TextStyle {
        variations: vec![FontVariation::new(b"wght", 900.0)],
        ..style(16.0)
    };
    let heavy = cx.shape("Wide words", &heavy_style);
    assert!(
        heavy.width > regular.width,
        "{} vs {}",
        heavy.width,
        regular.width
    );
    // The run draws the varied instance; the default one is unchanged.
    assert_ne!(
        heavy.runs[0].font.normalized_coords(),
        regular.runs[0].font.normalized_coords()
    );
    // Axes the face does not have change nothing.
    let unknown = TextStyle {
        variations: vec![FontVariation::new(b"ZZZZ", 1.0)],
        ..style(16.0)
    };
    assert_eq!(cx.shape("Wide words", &unknown), regular);
    // The same settings give the same face.
    assert_eq!(
        cx.shape("Wide words", &heavy_style).runs[0].font,
        heavy.runs[0].font
    );
}

#[test]
fn optical_sizing_follows_the_font_size() {
    let mut cx = ctx();
    let at = |cx: &mut FontContext, size: f32, auto: bool| {
        let s = TextStyle {
            optical_sizing: auto,
            ..style(size)
        };
        cx.shape("Hamburgefonstiv", &s).runs[0]
            .font
            .normalized_coords()
            .to_vec()
    };
    // Inter has an `opsz` axis (14–32): large text uses the display design.
    assert_ne!(at(&mut cx, 32.0, true), at(&mut cx, 32.0, false));
    // An explicit `opsz` wins.
    let explicit = TextStyle {
        optical_sizing: true,
        variations: vec![FontVariation::new(b"opsz", 14.0)],
        ..style(32.0)
    };
    let fixed = cx.shape("Hamburgefonstiv", &explicit).runs[0]
        .font
        .normalized_coords()
        .to_vec();
    assert_eq!(fixed, at(&mut cx, 14.0, true));
    // A separate optical size (scaled SVG text) is followed instead of
    // the size, unless an explicit `opsz` is set.
    let scaled = TextStyle {
        optical_sizing: true,
        optical_size: Some(32.0),
        ..style(1.0)
    };
    let coords = cx.shape("Hamburgefonstiv", &scaled).runs[0]
        .font
        .normalized_coords()
        .to_vec();
    assert_eq!(coords, at(&mut cx, 32.0, true));
    let coords = cx
        .shape(
            "Hamburgefonstiv",
            &TextStyle {
                variations: vec![FontVariation::new(b"opsz", 14.0)],
                ..scaled
            },
        )
        .runs[0]
        .font
        .normalized_coords()
        .to_vec();
    assert_eq!(coords, fixed);
}

#[test]
fn small_caps_are_synthesized_without_smcp() {
    let mut cx = ctx();
    let font = cx.resolve(&style(20.0)).swap_remove(0);
    if font.has_substitution(b"smcp") {
        return;
    }
    let caps = TextStyle {
        small_caps: SmallCaps::Lowercase,
        ..style(20.0)
    };
    let shaped = cx.shape("Hello", &caps);
    // "H" at full size, "ELLO" smaller.
    assert_eq!(shaped.runs.len(), 2);
    assert_eq!(shaped.runs[0].size, 20.0);
    assert!((shaped.runs[1].size - 14.0).abs() < 1e-3);
    let upper = cx.shape("ELLO", &style(14.0));
    let ids = |r: &rustomium_text::ShapedRun| r.glyphs.iter().map(|g| g.id).collect::<Vec<_>>();
    assert_eq!(ids(&shaped.runs[1]), ids(&upper.runs[0]));
    // Offsets are the source text's.
    assert_eq!(shaped.text_len, 5);
    assert_eq!(shaped.clusters.last().map(|c| c.end), Some(5));
    // All small caps shrink capitals too.
    let all = TextStyle {
        small_caps: SmallCaps::All,
        ..style(20.0)
    };
    let shaped = cx.shape("Hello", &all);
    assert_eq!(shaped.runs.len(), 1);
    assert!((shaped.runs[0].size - 14.0).abs() < 1e-3);
}

#[test]
fn kerning_and_ligature_features_change_shaping() {
    let mut cx = ctx();
    let plain = cx.shape("AV fi", &style(32.0));
    let off = cx.shape(
        "AV fi",
        &TextStyle {
            features: vec![
                FontFeature::new(b"kern", 0),
                FontFeature::new(b"liga", 0),
                FontFeature::new(b"calt", 0),
            ],
            ..style(32.0)
        },
    );
    // Without kerning "AV" is wider.
    assert!(off.width > plain.width, "{} vs {}", off.width, plain.width);
}

#[test]
fn variable_weight_changes_advances() {
    let mut cx = ctx();
    let regular = cx.shape("Wide words", &style(16.0));
    let bold = cx.shape("Wide words", &style(16.0).with_weight(FontWeight::BOLD));
    assert!(
        bold.width > regular.width,
        "{} vs {}",
        bold.width,
        regular.width
    );
    assert!(!bold.runs[0].font.normalized_coords().is_empty());
}

#[test]
fn features_are_applied() {
    let mut cx = ctx();
    // Tabular figures make "1" as wide as "0".
    let tnum = TextStyle {
        features: vec![FontFeature::new(b"tnum", 1)],
        ..style(16.0)
    };
    let one = cx.shape("1", &tnum).width;
    let zero = cx.shape("0", &tnum).width;
    assert!((one - zero).abs() < 0.01, "{one} vs {zero}");
}

#[test]
fn shaping_plans_are_kept_per_segment_properties() {
    // One face's plans are built once and reused: shaping in an order
    // that alternates features and directions gives what shaping each
    // text alone in a fresh context gives.
    let tnum = TextStyle {
        features: vec![FontFeature::new(b"tnum", 1)],
        ..style(16.0)
    };
    let plain = style(16.0);
    let texts: [(&str, &TextStyle); 6] = [
        ("1", &tnum),
        ("11", &plain),
        ("ab \u{5D0}\u{5D1}", &plain),
        ("111", &tnum),
        ("1111", &plain),
        ("\u{5D2}\u{5D3} cd", &plain),
    ];
    let glyphs = |s: &rustomium_text::ShapedText| -> Vec<(u32, u32, u32)> {
        s.runs
            .iter()
            .flat_map(|r| {
                r.glyphs
                    .iter()
                    .map(|g| (g.id, g.cluster, g.x_advance.to_bits()))
            })
            .collect()
    };
    let mut shared = ctx();
    for (text, st) in texts {
        let alone = ctx().shape(text, st);
        assert_eq!(glyphs(&shared.shape(text, st)), glyphs(&alone), "{text}");
    }
    // Tabular figures are still applied when the plan comes from the cache.
    let one = shared.shape("1", &tnum).width;
    let zero = shared.shape("0", &tnum).width;
    assert!((one - zero).abs() < 0.01, "{one} vs {zero}");
}

#[test]
fn caret_and_hit_testing() {
    let mut cx = ctx();
    let shaped = cx.shape("abc", &style(16.0));
    assert_eq!(shaped.caret_x(0), 0.0);
    let x1 = shaped.caret_x(1);
    let x3 = shaped.caret_x(3);
    assert!(x1 > 0.0 && (x3 - shaped.width).abs() < 0.01);
    assert_eq!(shaped.hit_test(-5.0), 0);
    assert_eq!(shaped.hit_test(x1 + 0.5), 1);
    assert_eq!(shaped.hit_test(shaped.width + 10.0), 3);
    let spans = shaped.selection_spans(1..3);
    assert_eq!(spans.len(), 1);
    assert!((spans[0].0 - x1).abs() < 0.01 && (spans[0].1 - x3).abs() < 0.01);
}

#[test]
fn carets_are_those_asked_for_one_by_one() {
    let mut cx = ctx();
    for text in [
        "",
        "abc",
        "office \u{1F600} e\u{301}x",
        "ab \u{5D0}\u{5D1}\u{5D2} cd",
        "\u{5D0}\u{5D1} 12",
    ] {
        let shaped = cx.shape(text, &style(16.0));
        let offsets = 0..=text.len() + 1;
        let single: Vec<f32> = offsets.clone().map(|o| shaped.caret_x(o)).collect();
        let together = shaped.carets(offsets);
        assert_eq!(together.len(), single.len());
        for (a, b) in together.iter().zip(&single) {
            assert!((a - b).abs() < 1e-3, "{text}: {together:?} {single:?}");
        }
    }
}

#[test]
fn rtl_runs_are_reversed() {
    let mut cx = ctx();
    // Hebrew is not covered by the bundled font, but bidi and run order still apply.
    let text = "ab \u{5D0}\u{5D1}\u{5D2}";
    let shaped = cx.shape(text, &style(16.0));
    assert!(!shaped.rtl);
    let rtl_run = shaped.runs.iter().find(|r| r.is_rtl()).expect("an RTL run");
    let clusters: Vec<u32> = rtl_run.glyphs.iter().map(|g| g.cluster).collect();
    let mut sorted = clusters.clone();
    sorted.sort_unstable_by(|a, b| b.cmp(a));
    assert_eq!(clusters, sorted, "RTL glyphs are in visual order");
}

#[test]
fn bidi_levels_and_visual_order() {
    let text = "abc \u{5D0}\u{5D1}";
    let levels = BidiLevels::new(text, BaseDirection::Auto);
    assert!(!levels.is_rtl());
    let runs = levels.runs();
    assert_eq!(runs.len(), 2);
    assert!(!runs[0].is_rtl() && runs[1].is_rtl());
    let rtl = BidiLevels::new("\u{5D0}\u{5D1} abc", BaseDirection::Auto);
    assert!(rtl.is_rtl());
    assert_eq!(visual_order(&[0, 1, 1, 0]), vec![0, 2, 1, 3]);
    assert_eq!(visual_order(&[1, 2, 1]), vec![2, 1, 0]);
}

#[test]
fn ascii_paragraphs_are_left_to_right() {
    // ASCII text in a left-to-right or auto paragraph: all levels 0 (the
    // fast path), as a non-ASCII left-to-right character beside it gives.
    for text in ["", "123", "a b\tc\n(d)", "x\u{e9}y"] {
        for base in [BaseDirection::Auto, BaseDirection::Ltr] {
            let l = BidiLevels::new(text, base);
            assert_eq!(l.base_level, 0, "{text:?}");
            assert_eq!(l.levels, vec![0; text.len()], "{text:?}");
        }
    }
    // In a right-to-left paragraph ASCII letters are embedded (level 2).
    let rtl = BidiLevels::new("ab", BaseDirection::Rtl);
    assert!(rtl.is_rtl());
    assert_eq!(rtl.levels, vec![2, 2]);
}

#[test]
fn grapheme_segmentation() {
    // e + combining acute is one grapheme; the family emoji ZWJ sequence is one grapheme.
    let text = "e\u{301}x\u{1F468}\u{200D}\u{1F469}\u{200D}\u{1F467}";
    let b = segment::grapheme_boundaries(text);
    assert_eq!(b, vec![0, 3, 4, text.len()]);
    assert_eq!(segment::next_grapheme_boundary(text, 0), 3);
    assert_eq!(segment::prev_grapheme_boundary(text, 4), 3);
}

#[test]
fn word_segmentation() {
    let text = "hello, big world";
    let words: Vec<&str> = segment::word_segments(text)
        .into_iter()
        .filter(|w| w.is_word)
        .map(|w| &text[w.start..w.end])
        .collect();
    assert_eq!(words, vec!["hello", "big", "world"]);
    assert_eq!(segment::next_word_boundary(text, 0), 5);
    assert_eq!(segment::prev_word_boundary(text, text.len()), 11);
    assert_eq!(
        segment::word_at(text, 8).map(|w| (w.start, w.end)),
        Some((7, 10))
    );
}

#[test]
fn line_break_opportunities() {
    let text = "a b\nc";
    let breaks = segment::line_breaks(text);
    let offsets: Vec<(usize, bool)> = breaks.iter().map(|b| (b.offset, b.mandatory)).collect();
    assert_eq!(offsets, vec![(2, false), (4, true), (5, true)]);
}

#[test]
fn greedy_line_breaking() {
    let mut cx = ctx();
    let st = style(16.0);
    let text = "The quick brown fox jumps over the lazy dog";
    let full = cx.shape(text, &st).width;
    let max = full / 2.5;
    let lines = cx.break_lines(text, &st, max);
    assert!(lines.len() >= 3, "{} lines", lines.len());
    for line in &lines {
        assert!(line.width() <= max + 0.01, "{} > {max}", line.width());
        assert!(!line.hard_break);
    }
    // Lines cover the text without gaps.
    assert_eq!(lines.first().map(|l| l.range.start), Some(0));
    assert_eq!(lines.last().map(|l| l.range.end), Some(text.len()));
    for pair in lines.windows(2) {
        assert_eq!(pair[0].range.end, pair[1].range.start);
    }
    // Everything fits on one line when wide enough.
    assert_eq!(cx.break_lines(text, &st, full + 1.0).len(), 1);
}

#[test]
fn mandatory_breaks_and_long_words() {
    let mut cx = ctx();
    let st = style(16.0);
    let lines = cx.break_lines("one\ntwo", &st, 1000.0);
    assert_eq!(lines.len(), 2);
    assert!(lines[0].hard_break);
    assert_eq!(lines[0].shaped.text_len, 3);

    let long = "Supercalifragilisticexpialidocious";
    let max = cx.shape(long, &st).width / 3.0;
    let lines = cx.break_lines(long, &st, max);
    assert!(lines.len() >= 3);
    assert!(lines.iter().all(|l| l.width() <= max + 0.01));
    assert_eq!(lines.last().map(|l| l.range.end), Some(long.len()));
}

#[test]
fn truncation_adds_ellipsis() {
    let mut cx = ctx();
    let st = style(14.0);
    let text = "A rather long tab title that will not fit";
    let full = cx.shape(text, &st).width;
    let truncated = cx.shape_truncated(text, &st, full / 2.0);
    assert!(truncated.width <= full / 2.0 + 0.01);
    assert!(truncated.text_len < text.len());
    let same = cx.shape_truncated("Short", &st, 500.0);
    assert_eq!(same.text_len, 5);
}

#[test]
fn registered_fonts_are_available_by_name() {
    use rustomium_text::{BUNDLED_FONT, FontRegistrationError};
    let mut cx = ctx();
    let named = |name: &str| TextStyle {
        families: vec![FontFamily::named(name)],
        ..style(16.0)
    };
    // Before registration the alias falls through to the bundled font's face
    // under its own name.
    assert_eq!(
        cx.resolve(&named("Runtime Alias"))[0].family_name(),
        BUNDLED_FAMILY
    );
    let families = cx
        .register_font_as(BUNDLED_FONT, "Runtime Alias", None, None)
        .expect("valid font");
    assert_eq!(families, vec!["Runtime Alias".to_owned()]);
    // Cached stacks are invalidated: the alias now resolves to its own face.
    assert_eq!(
        cx.resolve(&named("Runtime Alias"))[0].family_name(),
        "Runtime Alias"
    );
    assert_eq!(
        cx.register_font(BUNDLED_FONT.to_vec()),
        Ok(vec![BUNDLED_FAMILY.to_owned()])
    );
    assert_eq!(
        cx.register_font(Vec::new()),
        Err(FontRegistrationError::Empty)
    );
    assert_eq!(
        cx.register_font(b"not a font at all".to_vec()),
        Err(FontRegistrationError::Invalid)
    );
}

#[test]
fn shape_cache_stays_bounded_and_clears() {
    let mut c = ctx();
    let s = style(16.0);
    for i in 0..30_000 {
        c.shape(&format!("Cell {i} of a long table"), &s);
    }
    let (entries, bytes) = c.shape_cache_size();
    // Two generations of at most 8192 entries and about 3 MiB each.
    assert!(entries <= 2 * 8192, "{entries} entries");
    assert!(bytes < 8 << 20, "{bytes} bytes");
    // Recent text is still answered from the cache.
    let (hits, _) = c.shape_counts();
    c.shape("Cell 29999 of a long table", &s);
    assert_eq!(c.shape_counts().0, hits + 1);
    c.clear_shape_cache();
    assert_eq!(c.shape_cache_size(), (0, 0));
    let shaped = c.shape("Cell 1 of a long table", &s);
    assert!(shaped.width > 0.0);
}

#[test]
fn line_break_rules() {
    use rustomium_text::segment::{BreakRules, Strictness, WordRule, line_breaks_with};
    let offsets = |t: &str, word: WordRule, strictness: Strictness| -> Vec<usize> {
        line_breaks_with(t, BreakRules { strictness, word })
            .iter()
            .map(|b| b.offset)
            .collect()
    };
    let (n, s) = (WordRule::Normal, Strictness::Strict);
    assert_eq!(offsets("XXX/X", n, s), [4, 5]);
    // break-all: between letters, still not before the slash.
    assert_eq!(offsets("XXX/X", WordRule::BreakAll, s), [1, 2, 4, 5]);
    // keep-all keeps the breaks after hyphens, not those between CJK.
    assert_eq!(offsets("AB-CD-EF", WordRule::KeepAll, s), [3, 6, 8]);
    let cjk = "\u{6587}\u{6587}\u{6587}";
    assert_eq!(offsets(cjk, n, s), [3, 6, 9]);
    assert_eq!(offsets(cjk, WordRule::KeepAll, s), [9]);
    // auto-phrase: before kanji after hiragana.
    let ja = "\u{6771}\u{4eac}\u{3078}\u{884c}\u{304d}";
    assert_eq!(offsets(ja, WordRule::AutoPhrase, s), [9, 15]);
    // anywhere: every grapheme boundary.
    assert_eq!(offsets("ab  c", n, Strictness::Anywhere), [1, 2, 3, 4, 5]);
}
