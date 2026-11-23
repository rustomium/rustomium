//! Canvas 2D through the JavaScript API: drawing read back with
//! `getImageData()`, state, paths, text metrics, `ImageData`, `Path2D`,
//! `OffscreenCanvas` and `toDataURL()`.

use oxide_js::Runtime;
use rustomium_dom::{Dom, ParseOptions, parse_document};

fn run(js: &str) -> Vec<String> {
    let mut rt = Runtime::new_bare();
    let mut dom = Dom::new();
    let doc = parse_document(
        &mut dom,
        "<!doctype html><body><canvas id=c width=100 height=50></canvas>",
        ParseOptions::default(),
    );
    let env = rustomium_bindings::install(rt.vm_mut(), dom, "https://example.test/");
    rustomium_bindings::set_document(rt.vm_mut(), &env, doc);
    rt.set_step_limit(Some(200_000_000));
    if let Err(e) = rt.eval_script(js, "test.js") {
        return vec![format!("ERROR: {e}")];
    }
    let _ = rt.run_jobs();
    env.state
        .borrow()
        .console
        .iter()
        .map(|m| m.text.clone())
        .collect()
}

const PRE: &str = "const log = (...a) => console.log(a.join(' '));
const c = document.getElementById('c');
const ctx = c.getContext('2d');
const px = (x, y) => Array.from(ctx.getImageData(x, y, 1, 1).data).join(',');
";

#[test]
fn fill_rect_reads_back() {
    let out = run(&format!(
        "{PRE}
        ctx.fillStyle = '#0f0';
        ctx.fillRect(0, 0, 50, 50);
        log(px(25, 25), px(75, 25), ctx.fillStyle);
        log(c.getContext('2d') === ctx, ctx.canvas === c);
        "
    ));
    assert_eq!(out, ["0,255,0,255 0,0,0,0 #00ff00", "true true"]);
}

#[test]
fn state_and_attributes() {
    let out = run(&format!(
        "{PRE}
        ctx.globalAlpha = 0.5; ctx.save(); ctx.globalAlpha = 2; log(ctx.globalAlpha);
        ctx.globalAlpha = 0.25; ctx.restore(); log(ctx.globalAlpha);
        ctx.lineWidth = -1; log(ctx.lineWidth);
        ctx.lineCap = 'bogus'; ctx.lineJoin = 'round'; log(ctx.lineCap, ctx.lineJoin);
        ctx.setLineDash([1, 2, 3]); log(ctx.getLineDash().join(','));
        ctx.font = 'bold 20px serif'; log(ctx.font);
        ctx.font = 'bogus'; log(ctx.font);
        ctx.fillStyle = 'rgba(255, 0, 0, 0.5)'; log(ctx.fillStyle);
        ctx.fillStyle = 'nonsense'; log(ctx.fillStyle);
        ctx.globalCompositeOperation = 'multiply'; ctx.globalCompositeOperation = 'nope';
        log(ctx.globalCompositeOperation);
        ctx.translate(10, 20); const m = ctx.getTransform(); log(m.e, m.f);
        c.width = 100; log(ctx.globalAlpha, ctx.getTransform().e, ctx.font);
        "
    ));
    assert_eq!(
        out,
        [
            "0.5",
            "0.5",
            "1",
            "butt round",
            "1,2,3,1,2,3",
            "bold 20px serif",
            "bold 20px serif",
            "rgba(255, 0, 0, 0.5)",
            "rgba(255, 0, 0, 0.5)",
            "multiply",
            "10 20",
            "1 0 10px sans-serif",
        ]
    );
}

#[test]
fn paths_gradients_and_hit_tests() {
    let out = run(&format!(
        "{PRE}
        ctx.beginPath(); ctx.arc(50, 25, 20, 0, Math.PI * 2);
        log(ctx.isPointInPath(50, 25), ctx.isPointInPath(5, 5));
        const g = ctx.createLinearGradient(0, 0, 100, 0);
        g.addColorStop(0, '#f00'); g.addColorStop(1, '#f00');
        ctx.fillStyle = g;
        g.addColorStop(0.1, '#0f0'); g.addColorStop(0.9, '#0f0');
        ctx.fill();
        log(px(50, 25), px(2, 2));
        try {{ ctx.arc(0, 0, -1, 0, 1); }} catch (e) {{ log(e.name); }}
        try {{ g.addColorStop(2, 'red'); }} catch (e) {{ log(e.name); }}
        try {{ g.addColorStop(0, 'bogus'); }} catch (e) {{ log(e.name); }}
        const p = new Path2D('M 0 0 L 10 0 L 10 10 Z');
        log(ctx.isPointInPath(p, 8, 2), ctx.isPointInPath(p, 2, 8));
        ctx.lineWidth = 4;
        log(ctx.isPointInStroke(p, 10, 5));
        "
    ));
    assert_eq!(
        out,
        [
            "true false",
            "0,255,0,255 0,0,0,0",
            "IndexSizeError",
            "IndexSizeError",
            "SyntaxError",
            "true false",
            "true",
        ]
    );
}

#[test]
fn image_data_round_trip_and_composite() {
    let out = run(&format!(
        "{PRE}
        const d = ctx.createImageData(2, 2);
        d.data.set([10, 20, 30, 255, 10, 20, 30, 255, 10, 20, 30, 255, 10, 20, 30, 255]);
        ctx.putImageData(d, 5, 5);
        log(px(5, 5), px(6, 6), px(7, 7));
        const e = new ImageData(new Uint8ClampedArray(8), 2);
        log(e.width, e.height, e.data.length);
        try {{ new ImageData(0, 1); }} catch (x) {{ log(x.name); }}
        ctx.fillStyle = '#f00'; ctx.fillRect(0, 0, 100, 50);
        ctx.globalCompositeOperation = 'copy';
        ctx.fillStyle = 'rgba(0, 0, 255, 1)'; ctx.fillRect(0, 0, 10, 10);
        log(px(5, 5), px(50, 25));
        "
    ));
    assert_eq!(
        out,
        [
            "10,20,30,255 10,20,30,255 0,0,0,0",
            "2 1 8",
            "IndexSizeError",
            "0,0,255,255 0,0,0,0",
        ]
    );
}

#[test]
fn text_metrics_and_offscreen() {
    let out = run(&format!(
        "{PRE}
        ctx.font = '40px sans-serif';
        const m = ctx.measureText('Hello');
        log(m instanceof TextMetrics, m.width > 50 && m.width < 150, m.actualBoundingBoxAscent > 20);
        ctx.fillText('Hello', 0, 40);
        let ink = 0; const all = ctx.getImageData(0, 0, 100, 50).data;
        for (let i = 3; i < all.length; i += 4) if (all[i]) ink++;
        log(ink > 100);
        const oc = new OffscreenCanvas(10, 10);
        const o = oc.getContext('2d');
        o.fillStyle = 'blue'; o.fillRect(0, 0, 10, 10);
        log(Array.from(o.getImageData(5, 5, 1, 1).data).join(','), o.canvas === oc);
        ctx.drawImage(oc, 90, 0);
        log(px(95, 5));
        const u = c.toDataURL();
        log(u.startsWith('data:image/png;base64,'), document.createElement('canvas').toDataURL().length > 30);
        const z = document.createElement('canvas'); z.width = 0; log(z.toDataURL());
        "
    ));
    assert_eq!(
        out,
        [
            "true true true",
            "true",
            "0,0,255,255 true",
            "0,0,255,255",
            "true true",
            "data:,",
        ]
    );
}
