//! System font fallback: every character that some installed font covers
//! must be shaped with a font that has a glyph for it (no tofu), for CJK
//! (Simplified and Traditional Chinese, Japanese, Korean), Arabic, Hebrew
//! and emoji. Skipped for scripts no installed font covers.

use rustomium_text::{FontContext, FontFamily, TextStyle};

/// Characters of `text` (excluding spaces) rendered with `.notdef`, with the
/// name of the font used for them.
fn tofu(cx: &mut FontContext, text: &str, style: &TextStyle) -> Vec<(char, String)> {
    let shaped = cx.shape(text, style);
    let mut out = Vec::new();
    for run in &shaped.runs {
        for g in &run.glyphs {
            let c = text[g.cluster as usize..].chars().next().unwrap_or(' ');
            if g.id == 0 && !c.is_whitespace() && !c.is_control() {
                out.push((c, run.font.family_name().to_owned()));
            }
        }
    }
    out
}

/// Whether any installed family covers every non-space character of `text`
/// (otherwise the case is skipped: the machine has no such font).
fn installed_coverage(cx: &mut FontContext, text: &str) -> bool {
    let probe = TextStyle::default();
    let chars: Vec<char> = text.chars().filter(|c| !c.is_whitespace()).collect();
    let names = cx.family_names();
    names.iter().any(|name| {
        let fonts = cx.resolve(&TextStyle {
            families: vec![FontFamily::named(name)],
            ..probe.clone()
        });
        fonts
            .first()
            .is_some_and(|f| chars.iter().all(|&c| f.covers(c)))
    })
}

fn check(text: &str, families: Vec<FontFamily>, language: Option<&str>) {
    let mut cx = FontContext::with_system_fonts();
    if !installed_coverage(&mut cx, text) {
        eprintln!("skipped (no installed font covers {text:?})");
        return;
    }
    let style = TextStyle {
        families,
        size: 16.0,
        language: language.map(str::to_owned),
        ..TextStyle::default()
    };
    let missing = tofu(&mut cx, text, &style);
    assert!(
        missing.is_empty(),
        "tofu in {text:?} ({language:?}): {missing:?}"
    );
}

const ZH_HANS: &str =
    "该域名仅用于文档示例，无需获得许可。这并非一项服务，请勿将其用于测试和监控目的。";
const ZH_HANT: &str = "這個網域僅供文件範例使用，無需取得許可。";
const JA: &str = "このドメインはドキュメントの例で使用するためのものです。";
const KO: &str = "이 도메인은 문서의 예시에서 사용하기 위한 것입니다.";

#[test]
fn chinese_japanese_korean() {
    let ui = || vec![FontFamily::SystemUi, FontFamily::SansSerif];
    for (text, lang) in [(ZH_HANS, "zh"), (ZH_HANT, "zh-TW"), (JA, "ja"), (KO, "ko")] {
        check(text, ui(), Some(lang));
        // Without a `lang` attribute too, and after Latin text (the
        // fullwidth punctuation then follows a Latin run).
        check(text, ui(), None);
        check(&format!("Example: {text}"), vec![FontFamily::Serif], None);
    }
}

#[test]
fn arabic_hebrew_and_emoji() {
    let ui = || vec![FontFamily::SystemUi, FontFamily::SansSerif];
    check(
        "هذا النطاق مُخصص للاستخدام في أمثلة التوثيق",
        ui(),
        Some("ar"),
    );
    check("הדומיין הזה מיועד לשימוש בדוגמאות", ui(), Some("he"));
    check("Emoji \u{1F600}\u{1F680}\u{2764}\u{FE0F} ok", ui(), None);
}

#[test]
fn simplified_chinese_prefers_a_simplified_chinese_face() {
    // Windows' Han fallback is Yu Gothic (Japanese) even for `zh`; the first
    // character it lacks must not pull in a Traditional Chinese face (with
    // centered punctuation) when a Simplified Chinese one is installed.
    let mut cx = FontContext::with_system_fonts();
    let names = cx.family_names();
    if !names.iter().any(|n| n == "Microsoft YaHei UI") {
        eprintln!("skipped (no Microsoft YaHei UI)");
        return;
    }
    let style = TextStyle {
        families: vec![FontFamily::SystemUi, FontFamily::SansSerif],
        size: 16.0,
        ..TextStyle::default()
    };
    let shaped = cx.shape(ZH_HANS, &style);
    let fonts: Vec<&str> = shaped.runs.iter().map(|r| r.font.family_name()).collect();
    assert!(
        fonts.iter().all(|f| *f == "Microsoft YaHei UI"),
        "{fonts:?}"
    );
}
