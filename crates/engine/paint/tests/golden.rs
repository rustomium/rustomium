//! Golden-image tests: hand-styled documents laid out with the bundled font
//! (`FontSource::BundledOnly`) and rendered with the CPU renderer.
//!
//! Re-bless after an intentional visual change with:
//!
//! ```sh
//! RUSTOMIUM_BLESS=1 cargo test -p rustomium-paint --test golden
//! ```
//!
//! On mismatch the actual image is written to
//! `target/golden-failures/paint-<name>.png`.

use std::path::PathBuf;

use rustomium_dom::Dom;
use rustomium_gfx::{Color, CpuRenderer, RgbaImage};
use rustomium_layout::{Size, layout, testing::SimpleStyler};
use rustomium_text::FontContext;

/// Per-channel difference below which pixels count as equal.
const CHANNEL_TOLERANCE: u8 = 24;
/// Fraction of pixels allowed to exceed the channel tolerance.
const MAX_DIFFERING_FRACTION: f64 = 0.002;

fn golden_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/golden")
}

fn failure_dir() -> PathBuf {
    let target = std::env::var_os("CARGO_TARGET_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../../target"));
    target.join("golden-failures")
}

fn render(html: &str, css: &str, width: u32, height: u32) -> RgbaImage {
    let (dom, doc) = Dom::parse_html(html, Default::default());
    let styles = SimpleStyler::new(&dom, doc, css);
    let mut fonts = FontContext::bundled_only();
    let tree = layout(
        &dom,
        doc,
        &styles,
        &mut fonts,
        Size::new(width as f32, height as f32),
    );
    let list = rustomium_paint::paint(&tree);
    assert_eq!(list.depth(), 0, "display list must be balanced");
    CpuRenderer::deterministic().render(&list, width, height, 1.0, Color::WHITE)
}

fn check(name: &str, actual: &RgbaImage) {
    let path = golden_dir().join(format!("{name}.png"));
    if std::env::var_os("RUSTOMIUM_BLESS").is_some() {
        std::fs::create_dir_all(golden_dir()).expect("create golden dir");
        actual.save_png(&path).expect("write golden");
        return;
    }
    let expected = RgbaImage::load_png(&path).unwrap_or_else(|e| {
        panic!(
            "missing golden {}: {e}; run with RUSTOMIUM_BLESS=1",
            path.display()
        )
    });
    let diff = actual.compare(&expected, CHANNEL_TOLERANCE);
    let ok = diff.is_some_and(|d| d.differing_fraction() <= MAX_DIFFERING_FRACTION);
    if !ok {
        let dir = failure_dir();
        std::fs::create_dir_all(&dir).expect("create failure dir");
        let out = dir.join(format!("paint-{name}.png"));
        actual.save_png(&out).expect("write actual");
        panic!(
            "{name}: render differs from {} ({diff:?}); actual written to {}",
            path.display(),
            out.display()
        );
    }
}

const TYPOGRAPHY_HTML: &str = r##"<!doctype html>
<html><body>
<h1>Typography <span class="light">in rustOmium</span></h1>
<p class="lead">The quick brown fox jumps over the lazy dog. <b>Bold text</b>, <i>italic text</i>,
<u>underlined</u>, <s>struck through</s>, <span class="over">overlined</span> and
<a href="#">a link</a>. Text wraps at UAX&nbsp;#14 opportunities inside a fixed-width column.</p>
<p class="justify">Justified paragraph: Lorem ipsum dolor sit amet, consectetur adipiscing elit,
sed do eiusmod tempor incididunt ut labore et dolore magna aliqua. Ut enim ad minim veniam,
quis nostrud exercitation ullamco laboris.</p>
<p class="center">Centered text with <span class="caps">small caps-ish uppercase</span>.</p>
<p class="right">Right-aligned with H<sub>2</sub>O and E=mc<sup>2</sup>.</p>
<pre>pre:   preserved   spaces
and    line breaks</pre>
<p class="indent">Text-indent on the first line, letter-spacing on <span class="spaced">SPACED</span>
and word spacing in <span class="words">these few words</span>.</p>
<ul><li>First item</li><li>Second item with <code>code</code></li></ul>
<ol><li>One</li><li>Two</li><li>Three</li></ol>
<p class="deco">Wavy, dotted and dashed: <span class="wavy">wavy</span>
<span class="dotted">dotted</span> <span class="dashed">dashed</span>
<span class="hl">highlight</span>.</p>
</body></html>"##;

const TYPOGRAPHY_CSS: &str = r#"
body { font-family: sans-serif; font-size: 15px; color: #222; width: 440px; margin: 16px }
h1 { font-size: 26px; margin: 0 0 8px 0; color: #1a3d7c }
.light { font-weight: 300; color: #6a7f9f }
.lead { line-height: 1.5 }
.over { text-decoration: overline }
.justify { text-align: justify; color: #444 }
.center { text-align: center; background: #eef4ff; padding: 4px }
.caps { text-transform: uppercase; font-size: 12px; letter-spacing: 1px }
.right { text-align: right }
pre { background: #f4f4f4; border-left: 3px solid #999; padding: 4px 8px; font-size: 13px }
.indent { text-indent: 24px }
.spaced { letter-spacing: 4px }
.words { word-spacing: 10px }
.deco { margin-bottom: 0 }
.wavy { text-decoration: underline wavy #d33 }
.dotted { text-decoration: underline dotted #36c }
.dashed { text-decoration: underline dashed #3a3 }
.hl { background: #fff3a0; padding: 0 3px; border-radius: 3px }
"#;

#[test]
fn typography() {
    check(
        "typography",
        &render(TYPOGRAPHY_HTML, TYPOGRAPHY_CSS, 480, 640),
    );
}

const FLOATS_HTML: &str = r##"<!doctype html>
<html><body>
<div class="box">
  <div class="fl red">float left</div>
  <div class="fr blue">float right</div>
  <p>This paragraph flows around a left float and a right float. Its line boxes are shortened
  where the floats intrude, and return to the full width below them. More words follow so the
  text wraps several times around both floats and continues underneath.</p>
  <div class="clear">clear: both</div>
  <div class="fl small green">A</div><div class="fl small green">B</div><div class="fl small green">C</div>
  <p class="bfc">An <code>overflow: hidden</code> block next to floats becomes narrower instead of
  flowing underneath them.</p>
  <p class="after">After the floats, an inline-block <span class="ib">inline&#8209;block</span> and an
  image placeholder <img width="40" height="24"> sit on the line, with vertical-align
  <span class="ib mid">middle</span>.</p>
</div>
</body></html>"##;

const FLOATS_CSS: &str = r#"
body { font-family: sans-serif; font-size: 14px; margin: 12px; color: #222 }
.box { width: 456px; border: 1px solid #888; padding: 8px }
.fl { float: left; margin: 0 10px 6px 0; padding: 6px; color: white }
.fr { float: right; margin: 0 0 6px 10px; padding: 6px; color: white }
.red { background: #d9534f; width: 90px; height: 70px }
.blue { background: #337ab7; width: 110px; height: 110px }
.green { background: #3c9a5f }
.small { width: 30px; height: 30px; text-align: center; line-height: 30px; padding: 0 }
p { margin: 0 0 8px 0; line-height: 1.4 }
.clear { clear: both; background: #f0ad4e; padding: 4px; margin-bottom: 8px }
.bfc { overflow: hidden; background: #e8f0fe; padding: 4px }
.after { clear: left }
.ib { display: inline-block; background: #ddd; border: 1px solid #999; padding: 2px 6px; border-radius: 4px }
.mid { vertical-align: middle; font-size: 20px }
"#;

#[test]
fn floats() {
    check("floats", &render(FLOATS_HTML, FLOATS_CSS, 500, 420));
}

const BOX_MODEL_HTML: &str = r##"<!doctype html>
<html><body>
<div class="outer">
  <div class="content-box">content-box: width 200 + padding 20 + border 5</div>
  <div class="border-box">border-box: width 200 total</div>
  <div class="auto">margin: 0 auto, width 50%</div>
  <div class="minmax">max-width: 300px</div>
  <div class="collapse-a">margins collapse (20px)</div>
  <div class="collapse-b">between siblings (30px)</div>
  <div class="styles">
    <span class="b dashed">dashed</span>
    <span class="b dotted">dotted</span>
    <span class="b double">double</span>
    <span class="b groove">groove</span>
    <span class="b ridge">ridge</span>
    <span class="b inset">inset</span>
    <span class="b outset">outset</span>
  </div>
  <div class="round">border-radius</div>
  <div class="rel">relative +20,+6</div>
  <div class="pos">
    <div class="abs tl">abs top-left</div>
    <div class="abs br">abs bottom-right</div>
    <div class="abs z">z-index 2</div>
    <div class="clipper"><div class="big">overflow: hidden clips this long text that does not fit</div></div>
    <div class="fade">opacity 0.5</div>
  </div>
  <p class="hidden-wrap">visible <span class="invisible">hidden</span> visible</p>
</div>
</body></html>"##;

const BOX_MODEL_CSS: &str = r#"
body { font-family: sans-serif; font-size: 13px; margin: 10px; color: #111; background: #fafafa }
.outer { width: 460px; background: white; border: 1px solid #ccc; padding: 10px }
.content-box { width: 200px; padding: 10px; border: 5px solid #5b8def; background: #dde8fd; margin-bottom: 6px }
.border-box { box-sizing: border-box; width: 200px; padding: 10px; border: 5px solid #e06c75; background: #fbe3e5; margin-bottom: 6px }
.auto { width: 50%; margin: 0 auto 6px auto; background: #e5f5e0; text-align: center }
.minmax { max-width: 300px; background: #fff2cc; margin-bottom: 20px }
.collapse-a { background: #eee; margin-bottom: 20px }
.collapse-b { background: #eee; margin-top: 30px; margin-bottom: 10px }
.styles { line-height: 32px }
.b { border-width: 4px; border-color: #7a5cc4; padding: 2px 4px; margin-right: 4px }
.dashed { border-style: dashed }
.dotted { border-style: dotted }
.double { border-style: double; border-width: 6px }
.groove { border-style: groove; border-width: 6px }
.ridge { border-style: ridge; border-width: 6px }
.inset { border-style: inset }
.outset { border-style: outset }
.round { margin-top: 8px; width: 160px; height: 36px; background: #4a90d9; color: white; border-radius: 18px; border: 3px solid #2a5a99; text-align: center; line-height: 36px }
.rel { position: relative; left: 20px; top: 6px; width: 140px; background: #ffd8b0; margin-top: 6px }
.pos { position: relative; height: 120px; margin-top: 14px; background: #f3f3f3; border: 1px dashed #999 }
.abs { position: absolute; padding: 4px; color: white }
.tl { top: 6px; left: 6px; background: #8e44ad }
.br { bottom: 6px; right: 6px; background: #16a085 }
.z { top: 20px; left: 40px; background: #c0392b; z-index: 2 }
.clipper { position: absolute; left: 200px; top: 40px; width: 120px; height: 34px; overflow: hidden; border: 2px solid #333; background: #fff }
.big { width: 300px; background: #f9e79f }
.fade { position: absolute; left: 340px; top: 60px; width: 90px; height: 50px; background: #2c3e50; color: white; opacity: 0.5 }
.hidden-wrap { margin: 8px 0 0 0 }
.invisible { visibility: hidden }
"#;

#[test]
fn box_model() {
    check(
        "box-model",
        &render(BOX_MODEL_HTML, BOX_MODEL_CSS, 500, 560),
    );
}

/// Renders `html` through the real cascade (UA sheet + `<style>`), for
/// features the test styler does not know (flexbox, tables).
fn render_cascade(html: &str, width: u32, height: u32) -> RgbaImage {
    use rustomium_style::Stylist;
    use rustomium_style::computed::{ColorScheme, Device};
    let (dom, doc) = Dom::parse_html(html, Default::default());
    let device = Device {
        viewport_width: width as f32,
        viewport_height: height as f32,
        device_pixel_ratio: 1.0,
        color_scheme: ColorScheme::Light,
    };
    let styles = Stylist::new().resolve(&dom, doc, &device);
    let mut fonts = FontContext::bundled_only();
    let tree = layout(
        &dom,
        doc,
        &styles,
        &mut fonts,
        Size::new(width as f32, height as f32),
    );
    let list = rustomium_paint::paint(&tree);
    assert_eq!(list.depth(), 0, "display list must be balanced");
    CpuRenderer::deterministic().render(&list, width, height, 1.0, Color::WHITE)
}

const FLEX_HTML: &str = r##"<!doctype html>
<style>
body { font: 13px sans-serif; margin: 10px; color: #222 }
.row { display: flex; background: #eef2f7; border: 1px solid #9ab; margin-bottom: 8px; padding: 4px; gap: 4px }
.row > * { background: #4a90d9; color: white; padding: 4px 6px; border-radius: 3px }
.g1 { flex: 1 } .g2 { flex: 2 } .g3 { flex: 3 }
.tall { height: 70px; align-items: center; justify-content: space-between }
.tall > :nth-child(2) { align-self: stretch; background: #d9534f }
.tall > :nth-child(3) { align-self: flex-end; background: #3c9a5f }
.wrap { flex-wrap: wrap; width: 300px; align-content: flex-start }
.wrap > * { width: 80px; background: #8e6cc0 }
.col { flex-direction: column; height: 110px; width: 160px; float: left; margin-right: 8px }
.col > :nth-child(2) { flex: 1; background: #f0ad4e }
.rev { flex-direction: row-reverse; justify-content: flex-start }
.base { align-items: baseline }
.base .big { font-size: 26px; background: #2b6cb0 }
.auto > :last-child { margin-left: auto; background: #555 }
.ord > :first-child { order: 3; background: #c0392b }
.z { position: relative; height: 40px }
.z > * { width: 90px; height: 30px }
.z > :first-child { z-index: 1; background: #e67e22 }
.z > :nth-child(2) { margin-left: -40px; margin-top: 8px; background: #555 }
</style>
<div class=row><div class=g1>flex: 1</div><div class=g2>flex: 2</div><div class=g3>flex: 3</div></div>
<div class="row tall"><div>center</div><div>stretch</div><div>flex-end</div></div>
<div class="row wrap"><div>w1</div><div>w2</div><div>w3</div><div>w4</div><div>w5</div></div>
<div class="row col"><div>column</div><div>grows</div><div>end</div></div>
<div class="row col" style="justify-content: center; align-items: center"><div>centered</div><div style="flex: none">both axes</div></div>
<div style="clear: both"></div>
<div class="row rev"><div>1</div><div>2</div><div>3 (row-reverse)</div></div>
<div class="row base"><div class=big>Big</div><div>baseline</div><div>aligned</div></div>
<div class="row auto"><div>left</div><div>margin-left: auto</div></div>
<div class="row ord"><div>order: 3</div><div>second</div><div>third</div></div>
<div class="row z"><div>z-index: 1</div><div>overlapped</div><div>last</div></div>
"##;

#[test]
fn flex_gallery() {
    check("flex-gallery", &render_cascade(FLEX_HTML, 480, 590));
}

const TABLE_HTML: &str = r##"<!doctype html>
<style>
body { font: 13px sans-serif; margin: 10px; color: #222 }
table { margin-bottom: 10px }
.sep { border: 2px outset #999; border-spacing: 4px; background: #f4f4f4 }
.sep td, .sep th { border: 1px inset #999; padding: 3px 6px }
.sep caption { font-weight: bold; padding: 2px }
.col { border-collapse: collapse; width: 100% }
.col td, .col th { border: 1px solid #888; padding: 3px 6px }
.col th { background: #dde6f0 }
.col .thick { border: 3px solid #c0392b }
.col .dash { border: 2px dashed #2b6cb0 }
.col tr:nth-child(even) td { background: #f6f8fa }
.va td { height: 50px; border: 1px solid #aaa }
.fixed { table-layout: fixed; width: 300px; border-collapse: collapse }
.fixed td { border: 1px solid #3c9a5f; overflow: hidden }
</style>
<table class=sep><caption>Separated borders</caption>
<tr><th>Header</th><th>Second header</th><th>3</th></tr>
<tr><td rowspan=2>rowspan 2</td><td>cell</td><td>x</td></tr>
<tr><td colspan=2>colspan 2</td></tr>
</table>
<table class=col>
<thead><tr><th>Name</th><th>Value</th><th style="width: 30%">30%</th></tr></thead>
<tr><td>alpha</td><td class=thick>thick red wins</td><td>1</td></tr>
<tr><td>beta</td><td class=dash>dashed</td><td>2</td></tr>
<tr><td>gamma</td><td>plain</td><td align=right>3</td></tr>
</table>
<table class=va><tr><td valign=top>top</td><td valign=middle>middle</td><td valign=bottom>bottom</td>
<td style="font-size: 24px">Base</td><td>line</td></tr></table>
<table class=fixed><tr><td style="width: 60px">60px</td><td>auto</td><td>auto</td></tr>
<tr><td>a</td><td>fixed layout ignores this long content</td><td>c</td></tr></table>
<table width="80%" cellspacing=0 cellpadding=3 bgcolor="#f6f6ef"><tr><td bgcolor="#ff6600" colspan=3><b>Hacker-style</b> header</td></tr>
<tr><td align=right width=20>1.</td><td>Story title</td><td align=right>(site)</td></tr></table>
"##;

#[test]
fn table_gallery() {
    check("table-gallery", &render_cascade(TABLE_HTML, 480, 520));
}

const GRID_HTML: &str = r##"<!doctype html>
<style>
body { font: 13px sans-serif; margin: 10px; color: #222 }
.g { display: grid; background: #eef2f7; border: 1px solid #9ab; margin-bottom: 8px; padding: 4px; gap: 4px }
.g > * { background: #4a90d9; color: white; padding: 4px 6px; border-radius: 3px }
.fr { grid-template-columns: 80px 1fr 2fr }
.areas { grid-template-areas: "head head head" "side main main" "side foot foot"; grid-template-columns: 90px 1fr 1fr; grid-template-rows: auto 60px auto }
.areas > :nth-child(1) { grid-area: head; background: #2b6cb0 }
.areas > :nth-child(2) { grid-area: side; background: #8e6cc0 }
.areas > :nth-child(3) { grid-area: main; background: #3c9a5f }
.areas > :nth-child(4) { grid-area: foot; background: #555 }
.dense { grid-template-columns: repeat(4, 1fr); grid-auto-flow: dense; grid-auto-rows: 24px }
.dense .w { grid-column: span 2; background: #d9534f }
.dense .t { grid-row: span 2; background: #f0ad4e }
.fill { grid-template-columns: repeat(auto-fill, minmax(70px, 1fr)) }
.fill > * { background: #8e6cc0 }
.align { grid-template-columns: repeat(3, 100px); grid-template-rows: 50px; justify-content: space-evenly }
.align > :nth-child(1) { align-self: start; justify-self: start }
.align > :nth-child(2) { align-self: center; justify-self: center; background: #3c9a5f }
.align > :nth-child(3) { align-self: end; justify-self: end; background: #d9534f }
.fit { grid-template-columns: fit-content(120px) minmax(60px, max-content) 1fr }
.over { grid-template-columns: 1fr 1fr; position: relative }
.over > :nth-child(1) { grid-area: 1 / 1 / 2 / 3; background: #555 }
.over > :nth-child(2) { grid-area: 1 / 2; z-index: 1; margin: 6px; background: #e67e22 }
</style>
<div class="g fr"><div>80px</div><div>1fr</div><div>2fr</div><div>auto-placed</div></div>
<div class="g areas"><div>head</div><div>side</div><div>main</div><div>foot</div></div>
<div class="g dense"><div>1</div><div class=w>span 2</div><div class=w>span 2</div><div class=t>tall</div><div>5</div><div>6</div><div>7</div></div>
<div class="g fill"><div>a</div><div>b</div><div>c</div><div>d</div><div>e</div><div>f</div><div>g</div></div>
<div class="g align"><div>start</div><div>center</div><div>end</div></div>
<div class="g fit"><div>fit-content clamps this long text</div><div>max</div><div>rest</div></div>
<div class="g over"><div>spanning two columns underneath</div><div>z-index: 1</div></div>
"##;

#[test]
fn grid_gallery() {
    check("grid-gallery", &render_cascade(GRID_HTML, 480, 600));
}

const TRANSFORM_HTML: &str = r##"<!doctype html>
<style>
body { font: 13px sans-serif; margin: 10px; color: #222 }
.cell { display: inline-block; width: 100px; height: 100px; margin: 8px; border: 1px dashed #bbb; vertical-align: top }
.b { width: 60px; height: 40px; margin: 30px 20px; background: #4a90d9; color: white; border: 2px solid #2b6cb0; font-size: 11px }
.r { transform: rotate(30deg) }
.s { transform: scale(1.4, 0.6) }
.k { transform: skew(20deg, 5deg); background: #8e6cc0 }
.t { transform: translate(15px, -10px); background: #3c9a5f }
.o { transform: rotate(-45deg); transform-origin: 0 0; background: #d9534f }
.i { rotate: 15deg; scale: 0.8; translate: 5px 5px; background: #f0ad4e }
.m { transform: matrix(1, 0.3, -0.3, 1, 0, 0); background: #555 }
.d { transform: perspective(200px) rotateY(50deg); background: #2b6cb0 }
.nest { transform: rotate(10deg) } .nest > div { transform: rotate(20deg); width: 40px; height: 20px; background: #e67e22; margin: 8px }
.ar { width: 80px; aspect-ratio: 16 / 9; background: #3c9a5f; margin: 8px }
</style>
<div class=cell><div class="b r">rotate</div></div><div class=cell><div class="b s">scale</div></div><div class=cell><div class="b k">skew</div></div><div class=cell><div class="b t">translate</div></div>
<div class=cell><div class="b o">origin</div></div><div class=cell><div class="b i">individual</div></div><div class=cell><div class="b m">matrix</div></div><div class=cell><div class="b d">3d flat</div></div>
<div class=cell><div class="b nest"><div></div></div></div><div class=cell><div class=ar></div></div>
"##;

#[test]
fn transform_gallery() {
    check(
        "transform-gallery",
        &render_cascade(TRANSFORM_HTML, 480, 500),
    );
}
