//! Geometry and font interfaces on the real layout: SVG elements'
//! `getBBox()`, `getCTM()`, `getScreenCTM()` and `getBoundingClientRect()`,
//! and `document.fonts` with `@font-face` rules and scripts' faces. Test
//! pages report through `document.title`.

use std::time::{Duration, Instant};

use rustomium_ipc::{ThreadLauncher, Transport};
use rustomium_net::{NetClient, NetConfig};
use rustomium_renderer::{
    FromRenderer, NavigationId, RendererHandle, RendererOptions, Viewport, load_blocking,
    spawn_renderer,
};

const VIEWPORT: Viewport = Viewport {
    width: 800.0,
    height: 600.0,
    scale: 1.0,
    dark: false,
};

fn renderer() -> RendererHandle {
    let net = NetClient::launch_in_process(NetConfig::default()).expect("net");
    let launcher = ThreadLauncher {
        transport: Transport::InProcessSerialized,
    };
    spawn_renderer(
        &launcher,
        net,
        RendererOptions {
            system_fonts: false,
            ..RendererOptions::default()
        },
        None,
    )
    .expect("renderer")
}

/// Loads `html` as a `data:` page; returns the renderer and the title.
fn load(html: &str) -> (RendererHandle, String) {
    let r = renderer();
    let url = format!(
        "data:text/html,{}",
        html.replace('%', "%25").replace('#', "%23")
    );
    let out = load_blocking(&r, NavigationId(1), &url, VIEWPORT, Duration::from_secs(60));
    assert!(out.complete, "load did not complete");
    (r, out.title)
}

/// The title of the page once it has one that starts with `done`.
fn done(html: &str) -> String {
    let (r, title) = load(html);
    if title.starts_with("done") {
        return title;
    }
    let deadline = Instant::now() + Duration::from_secs(30);
    let mut last = title;
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        assert!(!left.is_zero(), "timed out; last title {last:?}");
        match r.recv_timeout(left) {
            Ok(Some(FromRenderer::Title(title))) => {
                if title.starts_with("done") {
                    return title;
                }
                last = title;
            }
            Ok(Some(FromRenderer::FrameReady { .. })) => {
                let _ = r.frames().take();
            }
            Ok(Some(_)) => {}
            Ok(None) | Err(_) => panic!("no title; last title {last:?}"),
        }
    }
}

#[test]
fn svg_elements_tell_where_they_are() {
    let title = done(
        r#"<!doctype html><body style="margin:0"><div style="height:50px"></div>
        <svg id=root width=200 height=100 viewBox="0 0 100 50" style="display:block;margin-left:10px">
        <g id=g transform="translate(20 10)"><rect id=a x=5 y=5 width=10 height=20 stroke=red stroke-width=4 />
        <circle id=c cx=30 cy=10 r=5 /></g>
        <path id=p d="M0 0H30V40"/><g id=none style="display:none"><rect id=n width=3 height=4 /></g>
        <text id=t x=0 y=40 font-size=10>AB</text></svg>
        <script>
        const $ = (i) => document.getElementById(i);
        const box = (r) => [r.x, r.y, r.width, r.height].map((v) => +v.toFixed(2)).join(',');
        const m = (m) => [m.a, m.b, m.c, m.d, m.e, m.f].map((v) => +v.toFixed(2)).join(',');
        const pt = $('root').createSVGPoint(); pt.x = 110; pt.y = 90;
        const at = pt.matrixTransform($('g').getScreenCTM().inverse());
        document.title = ['done', box($('a').getBBox()), box($('g').getBBox()), m($('a').getCTM()), m($('a').getScreenCTM()),
          box($('a').getBoundingClientRect()), box($('n').getBBox()), box($('n').getBoundingClientRect()),
          $('p').getTotalLength(), $('p').getPointAtLength(40).y, `${at.x},${at.y}`,
          $('t').getNumberOfChars(), $('t').getComputedTextLength() > 5].join(' | ');
        </script>"#,
    );
    assert_eq!(
        title,
        "done | 5,5,10,20 | 5,5,30,20 | 2,0,0,2,40,20 | 2,0,0,2,50,70 | 60,80,20,40 | \
         0,0,3,4 | 0,0,0,0 | 70 | 10 | 30,10 | 2 | true"
    );
}

/// The Ahem subset font, every glyph of which is 1em wide.
fn ahem() -> String {
    let data = include_bytes!("../../engine/text/tests/fixtures/ahem-subset.woff2");
    let mut out = String::from("data:font/woff2;base64,");
    const DIGITS: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    for c in data.chunks(3) {
        let n = (u32::from(c[0]) << 16)
            | (u32::from(*c.get(1).unwrap_or(&0)) << 8)
            | u32::from(*c.get(2).unwrap_or(&0));
        for i in 0..4 {
            if i <= c.len() {
                out.push(DIGITS[(n >> (18 - 6 * i)) as usize & 63] as char);
            } else {
                out.push('=');
            }
        }
    }
    out
}

/// The characters of a text are kept between questions, until something
/// changes.
#[test]
fn svg_text_positions_follow_changes() {
    let title = done(
        &r#"<!doctype html><style>@font-face { font-family: A; src: url(FONT) format("woff2") }
        text { font: 10px A } .big { font-size: 20px }</style><body>
        <svg width=400 height=100><text id=t x=0 y=20>ABC<tspan id=s dx=5>DE</tspan>F</text>
        <text id=u x=100 y=50>AB</text></svg><script>(async () => {
        await document.fonts.load('10px A', 'ABCDEF');
        const [t, s, u] = ['t', 's', 'u'].map((i) => document.getElementById(i));
        const x = (e) => Array.from({ length: e.getNumberOfChars() }, (_, i) => +e.getStartPositionOfChar(i).x.toFixed(1)).join(',');
        const all = () => [x(t), x(s), x(u), t.getComputedTextLength().toFixed(0), s.getComputedTextLength().toFixed(0),
          t.getSubStringLength(2, 2).toFixed(0), s.getBBox().x, t.getEndPositionOfChar(5).x, s.getExtentOfChar(1).width].join(' ');
        const out = [all(), all()];
        s.firstChild.data = 'D'; out.push(x(t) + ' ' + x(s));
        t.setAttribute('x', 7); out.push(x(t) + ' ' + x(s));
        u.classList.add('big'); out.push(x(u) + ' ' + x(t));
        t.style.display = 'none'; out.push(t.getNumberOfChars() + ' ' + x(u));
        t.style.display = ''; s.remove(); out.push(x(t) + ' ' + s.getNumberOfChars());
        for (const i of [2, -1]) try { u.getStartPositionOfChar(i); } catch (e) { out.push(e.name); }
        document.title = 'done | ' + out.join(' | ');
        })().catch((e) => { document.title = 'done ' + e; });</script>"#
            .replace("FONT", &ahem()),
    );
    assert_eq!(
        title,
        "done | 0,10,20,35,45,55 35,45 100,110 60 20 20 35 65 10 | \
         0,10,20,35,45,55 35,45 100,110 60 20 20 35 65 10 | 0,10,20,35,45 35 | \
         7,17,27,42,52 42 | 100,120 7,17,27,42,52 | 0 100,120 | 7,17,27,37 0 | \
         IndexSizeError | IndexSizeError"
    );
}

/// `document.fonts` has the faces of the `@font-face` rules; `load()` loads
/// one no text uses.
#[test]
fn font_face_rules_are_in_document_fonts() {
    let title = done(
        &r#"<!doctype html><style id=st>
        @font-face { font-family: One; src: url(FONT) format("woff2"); font-weight: 700; unicode-range: U+41-5A }
        @media print { @font-face { font-family: Print; src: url(x) } }</style><body>
        <script>(async () => {
        const out = [document.fonts.size];
        const [f] = document.fonts;
        out.push(f.family, f.weight, f.unicodeRange, f.status, document.fonts.check('16px One', 'A'));
        const events = [];
        document.fonts.onloadingdone = (e) => events.push(e.fontfaces.length, e.fontfaces[0] === f);
        const faces = await document.fonts.load('bold 16px One', 'A');
        out.push(faces.length, faces[0] === f, f.status, document.fonts.check('16px One', 'A'));
        await document.fonts.ready;
        out.push(...events);
        document.getElementById('st').remove();
        out.push(document.fonts.size, document.fonts.has(f));
        document.title = 'done ' + out.join(' ');
        })().catch((e) => { document.title = 'done ' + e; })</script>"#
            .replace("FONT", &ahem()),
    );
    assert_eq!(
        title,
        "done 1 One 700 U+41-5A unloaded false 1 true loaded true 1 true 0 false"
    );
}

/// A script's face is used while it is in `document.fonts`, with the
/// descriptors it has then; one that is not loaded loads once text needs it.
#[test]
fn script_faces_are_used_while_they_are_in_document_fonts() {
    let title = done(
        &r#"<!doctype html><body><span id=s style="font:20px Mine, sans-serif">AB</span>
        <span id=l style="font:20px Lazy, sans-serif">AB</span>
        <script>(async () => {
        const s = document.getElementById('s'), out = [];
        const wide = () => out.push(s.getBoundingClientRect().width === 40);
        const f = new FontFace('Mine', 'url(FONT)');
        await f.load();
        wide();
        document.fonts.add(f); wide();
        f.family = 'Other'; wide();
        f.family = 'Mine'; wide();
        document.fonts.delete(f); wide();
        const lazy = new FontFace('Lazy', 'url(FONT)');
        const idle = new FontFace('Idle', 'url(FONT)');
        document.fonts.add(lazy).add(idle);
        await lazy.loaded;
        out.push(document.getElementById('l').getBoundingClientRect().width === 40, idle.status);
        document.title = 'done ' + out.join(' ');
        })().catch((e) => { document.title = 'done ' + e; })</script>"#
            .replace("FONT", &ahem()),
    );
    assert_eq!(title, "done false true false true false true unloaded");
}

/// `document.fonts.ready` asked for while the document is parsed waits for
/// the fonts its text turns out to need.
#[test]
fn fonts_are_ready_when_the_document_and_its_fonts_are_loaded() {
    let title = done(
        &r#"<!doctype html><style>@font-face { font-family: One; src: url(FONT) }</style>
        <script>document.fonts.ready.then((set) => {
            const s = document.getElementById('s');
            document.title = `done ${document.readyState} ${set.check('20px One')} ${s.getBoundingClientRect().width}`;
        })</script><body><span id=s style="font:20px One">AB</span>"#
            .replace("FONT", &ahem()),
    );
    assert_eq!(title, "done complete true 40");
}
