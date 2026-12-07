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

#[test]
fn filters_canvas_filter_and_layers() {
    let out = run(&format!(
        "{PRE}
        log(ctx.filter);
        ctx.filter = 'blur(10)'; log(ctx.filter);
        ctx.filter = 'invert(100%)'; log(ctx.filter);
        ctx.fillStyle = '#f00'; ctx.fillRect(0, 0, 10, 10);
        log(px(5, 5));
        ctx.filter = new CanvasFilter({{name: 'colorMatrix', type: 'hueRotate', values: 90}});
        log(String(ctx.filter));
        ctx.fillRect(20, 0, 10, 10);
        log(px(25, 5));
        try {{ new CanvasFilter({{name: 'gaussianBlur'}}); }} catch (e) {{ log(e.name); }}
        ctx.filter = 'none';
        ctx.globalAlpha = 0.5;
        ctx.beginLayer();
        log(ctx.globalAlpha);
        ctx.fillStyle = '#00f'; ctx.fillRect(40, 0, 10, 10);
        log(px(45, 5));
        try {{ ctx.restore(); }} catch (e) {{ log(e.name); }}
        ctx.endLayer();
        log(ctx.globalAlpha, px(45, 5));
        try {{ ctx.endLayer(); }} catch (e) {{ log(e.name); }}
        try {{ ctx.beginLayer({{filter: {{name: 'colorMatrix', values: 'foo'}}}}); }} catch (e) {{ log(e.name); }}
        try {{ ctx.endLayer(); }} catch (e) {{ log(e.name); }}
        "
    ));
    assert_eq!(
        out,
        [
            "none",
            "none",
            "invert(100%)",
            "0,255,255,255",
            "[object CanvasFilter]",
            "0,91,0,255",
            "TypeError",
            "1",
            "0,0,0,0",
            "InvalidStateError",
            "0.5 0,0,255,128",
            "InvalidStateError",
            "TypeError",
            "InvalidStateError",
        ]
    );
}

#[test]
fn jpeg_and_webp_encoding() {
    let out = run(&format!(
        "{PRE}
        ctx.fillStyle = '#0f0'; ctx.fillRect(0, 0, 100, 50);
        log(c.toDataURL('image/jpeg').slice(0, 23), c.toDataURL('image/webp', 0.5).slice(0, 23));
        log(c.toDataURL('IMAGE/JPEG', 0.1).length < c.toDataURL('image/jpeg', 1).length);
        log(c.toDataURL('image/gif').slice(0, 22));
        const oc = new OffscreenCanvas(4, 4); oc.getContext('2d');
        oc.convertToBlob({{type: 'image/jpeg', quality: 0.8}}).then((b) => log(b.type, b.size > 100));
        "
    ));
    assert_eq!(
        out,
        [
            "data:image/jpeg;base64, data:image/webp;base64,",
            "true",
            "data:image/png;base64,",
            "image/jpeg true",
        ]
    );
}

#[test]
fn structured_clone_of_image_data_and_bitmaps() {
    let out = run(&format!(
        "{PRE}
        const d = new ImageData(new Uint8ClampedArray([1, 2, 3, 4, 5, 6, 7, 8]), 2);
        const d2 = structuredClone(d);
        log(d2 instanceof ImageData, d2 !== d, d2.width, d2.height, Array.from(d2.data).join(','), d2.colorSpace);
        ctx.fillStyle = '#0f0'; ctx.fillRect(0, 0, 4, 4);
        createImageBitmap(c, 0, 0, 4, 4).then((b) => {{
          const copy = structuredClone(b);
          log(copy instanceof ImageBitmap, copy.width, copy.height, b.width);
          const moved = structuredClone(b, {{transfer: [b]}});
          log(moved.width, b.width);
          try {{ structuredClone(b, {{transfer: [b]}}); }} catch (e) {{ log(e.name); }}
          const o = new OffscreenCanvas(5, 5);
          try {{ structuredClone(o); }} catch (e) {{ log(e.name); }}
          const o2 = structuredClone(o, {{transfer: [o]}});
          log(o2 instanceof OffscreenCanvas, o2.width, o.width);
          const t = new OffscreenCanvas(5, 5); t.getContext('2d');
          try {{ structuredClone(t, {{transfer: [t]}}); }} catch (e) {{ log(e.name); }}
        }});
        "
    ));
    assert_eq!(
        out,
        [
            "true true 2 1 1,2,3,4,5,6,7,8 srgb",
            "true 4 4 4",
            "4 0",
            "DataCloneError",
            "DataCloneError",
            "true 5 0",
            "InvalidStateError",
        ]
    );
}

/// A view host with one decoded `<img>` of a given origin-cleanliness.
#[derive(Debug)]
struct ImageHost {
    clean: bool,
}

impl rustomium_bindings::ViewHost for ImageHost {
    fn image_status(&self, _node: rustomium_dom::NodeId) -> Option<(bool, f64, f64)> {
        Some((true, 2.0, 2.0))
    }
    fn image_data(&self, _node: rustomium_dom::NodeId) -> Option<rustomium_canvas::Image> {
        Some(rustomium_canvas::Image::from_rgba(
            rustomium_gfx::RgbaImage {
                width: 2,
                height: 2,
                data: vec![255; 16],
            },
        ))
    }
    fn image_origin_clean(&self, _node: rustomium_dom::NodeId) -> bool {
        self.clean
    }
}

fn run_with_image(clean: bool, js: &str) -> Vec<String> {
    let mut rt = Runtime::new_bare();
    let mut dom = Dom::new();
    let doc = parse_document(
        &mut dom,
        "<!doctype html><body><canvas id=c width=100 height=50></canvas><img id=i src=x.png>",
        ParseOptions::default(),
    );
    let env = rustomium_bindings::install(rt.vm_mut(), dom, "https://example.test/");
    rustomium_bindings::set_document(rt.vm_mut(), &env, doc);
    rustomium_bindings::view::set_view_host(&env, Some(std::rc::Rc::new(ImageHost { clean })));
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

#[test]
fn cross_origin_images_taint_the_canvas() {
    let js = format!(
        "{PRE}
        const img = document.getElementById('i');
        const pat = ctx.createPattern(img, 'repeat');
        const other = document.createElement('canvas').getContext('2d');
        other.fillStyle = pat;
        other.fillRect(0, 0, 4, 4);
        try {{ other.getImageData(0, 0, 1, 1); log('pattern used: clean'); }} catch (e) {{ log(e.name); }}
        ctx.drawImage(img, 0, 0);
        log(px(1, 1));
        "
    );
    // A same-origin image leaves the canvases readable.
    assert_eq!(
        run_with_image(true, &js),
        ["pattern used: clean", "255,255,255,255"]
    );
    let js = format!(
        "{PRE}
        const img = document.getElementById('i');
        const pat = ctx.createPattern(img, 'repeat');
        const other = document.createElement('canvas').getContext('2d');
        other.fillStyle = pat;
        try {{ other.getImageData(0, 0, 1, 1); log('clean'); }} catch (e) {{ log(e.name); }}
        other.fillRect(0, 0, 4, 4);
        try {{ other.getImageData(0, 0, 1, 1); }} catch (e) {{ log(e.name); }}
        try {{ other.canvas.toDataURL(); }} catch (e) {{ log(e.name); }}
        ctx.drawImage(img, 0, 0);
        try {{ c.toBlob(() => {{}}); }} catch (e) {{ log(e.name); }}
        const third = document.createElement('canvas').getContext('2d');
        third.drawImage(c, 0, 0);
        try {{ third.getImageData(0, 0, 1, 1); }} catch (e) {{ log('via canvas', e.name); }}
        createImageBitmap(img).then((b) => {{
          try {{ structuredClone(b); }} catch (e) {{ log('bitmap', e.name); }}
        }});
        "
    );
    assert_eq!(
        run_with_image(false, &js),
        [
            "clean",
            "SecurityError",
            "SecurityError",
            "SecurityError",
            "via canvas SecurityError",
            "bitmap DataCloneError",
        ]
    );
}

/// `ImageBitmapRenderingContext` on `<canvas>` and `OffscreenCanvas`; a
/// WebGL `OffscreenCanvas` context is `null` without a GL service (and the
/// canvas keeps no context, so another kind can still be asked for).
#[test]
fn bitmap_renderer_and_offscreen_webgl_without_gpu() {
    let out = run(&format!(
        "{PRE}
        const src = new OffscreenCanvas(4, 4);
        const sx = src.getContext('2d'); sx.fillStyle = '#f00'; sx.fillRect(0, 0, 4, 4);
        const oc = new OffscreenCanvas(4, 4);
        const br = oc.getContext('bitmaprenderer');
        log(br instanceof ImageBitmapRenderingContext, br.canvas === oc, oc.getContext('bitmaprenderer') === br, oc.getContext('2d') === null);
        const bmp = src.transferToImageBitmap();
        br.transferFromImageBitmap(bmp);
        log(bmp.width, bmp.height);
        ctx.drawImage(oc, 0, 0);
        log(px(1, 1));
        const el = document.createElement('canvas').getContext('bitmaprenderer');
        log(el instanceof ImageBitmapRenderingContext);
        try {{ br.transferFromImageBitmap(bmp); }} catch (e) {{ log(e.name); }}
        const g = new OffscreenCanvas(2, 2);
        log(g.getContext('webgl2') === null, g.getContext('webgl') === null, g.getContext('2d') !== null);
        "
    ));
    assert_eq!(
        out,
        [
            "true true true true",
            "0 0",
            "255,0,0,255",
            "true",
            "InvalidStateError",
            "true true true"
        ]
    );
}
