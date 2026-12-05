//! WebGL canvases in headless screenshots: their pixels live in GPU
//! surfaces, which the CPU renderer of `--screenshot` reads back.

use std::path::Path;
use std::time::Duration;

mod support;

/// A cleared WebGL canvas, one with a drawn triangle, and a 2D canvas.
/// The title says whether WebGL was available.
const PAGE: &str = r#"<!doctype html><title>start</title>
<style>
body { margin: 0; background: #fff }
canvas { position: absolute; top: 0; width: 100px; height: 100px }
</style>
<canvas id=clear width=100 height=100 style="left:0"></canvas>
<canvas id=tri width=100 height=100 style="left:120px"></canvas>
<canvas id=two width=100 height=100 style="left:240px"></canvas>
<script>
const a = document.getElementById('clear').getContext('webgl');
const b = document.getElementById('tri').getContext('webgl');
if (a && b) {
  a.clearColor(0, 1, 0, 1);
  a.clear(a.COLOR_BUFFER_BIT);

  b.clearColor(0, 0, 1, 1);
  b.clear(b.COLOR_BUFFER_BIT);
  const shader = (type, src) => {
    const s = b.createShader(type);
    b.shaderSource(s, src);
    b.compileShader(s);
    return s;
  };
  const p = b.createProgram();
  b.attachShader(p, shader(b.VERTEX_SHADER,
    'attribute vec2 pos; void main() { gl_Position = vec4(pos, 0.0, 1.0); }'));
  b.attachShader(p, shader(b.FRAGMENT_SHADER,
    'precision mediump float; void main() { gl_FragColor = vec4(1.0, 0.0, 0.0, 1.0); }'));
  b.linkProgram(p);
  b.useProgram(p);
  const buf = b.createBuffer();
  b.bindBuffer(b.ARRAY_BUFFER, buf);
  b.bufferData(b.ARRAY_BUFFER, new Float32Array([-1, -1, 1, -1, 0, 1]), b.STATIC_DRAW);
  const loc = b.getAttribLocation(p, 'pos');
  b.enableVertexAttribArray(loc);
  b.vertexAttribPointer(loc, 2, b.FLOAT, false, 0, 0);
  b.drawArrays(b.TRIANGLES, 0, 3);
  document.title = b.getError() === 0 ? 'gl' : 'gl-error';
} else {
  document.title = 'nogl';
}
const c = document.getElementById('two').getContext('2d');
c.fillStyle = '#ff0';
c.fillRect(0, 0, 100, 100);
</script>"#;

fn screenshot(extra: &[&str], out: &Path, page: &Path) -> String {
    let output = support::run(
        support::browser()
            .args(extra)
            .args([
                "--content-only",
                "--width",
                "400",
                "--height",
                "300",
                "--screenshot",
            ])
            .arg(out)
            .arg(page),
        Duration::from_secs(120),
    );
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    assert!(output.status.success(), "{stderr}");
    stderr
}

fn pixel(image: &rustomium_gfx::RgbaImage, x: u32, y: u32) -> [u8; 4] {
    let i = ((y * image.width + x) * 4) as usize;
    image.data[i..i + 4].try_into().unwrap()
}

fn assert_near(image: &rustomium_gfx::RgbaImage, x: u32, y: u32, want: [u8; 3], what: &str) {
    let got = pixel(image, x, y);
    let close = got[..3].iter().zip(want).all(|(g, w)| g.abs_diff(w) <= 8);
    assert!(close, "{what} at ({x}, {y}): got {got:?}, want {want:?}");
}

#[test]
fn webgl_canvases_appear_in_headless_screenshots() {
    let _gpu = support::gpu_lock();
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join("webgl-screenshot");
    std::fs::create_dir_all(&dir).unwrap();
    let page = dir.join("page.html");
    std::fs::write(&page, PAGE).unwrap();
    for (name, extra) in [("multi", &[][..]), ("single", &["--single-process"][..])] {
        let out = dir.join(format!("{name}.png"));
        let log = screenshot(extra, &out, &page);
        if log.contains("\"nogl\"") {
            eprintln!("skipped: no WebGL (no GPU adapter): {log}");
            return;
        }
        assert!(log.contains("\"gl\""), "{name}: {log}");
        let image = rustomium_gfx::RgbaImage::load_png(&out).unwrap();
        let what = |s: &str| format!("{name}: {s} ({})", out.display());
        assert_near(&image, 50, 50, [0, 255, 0], &what("cleared WebGL canvas"));
        assert_near(&image, 2, 97, [0, 255, 0], &what("cleared WebGL canvas"));
        assert_near(&image, 170, 60, [255, 0, 0], &what("WebGL triangle"));
        assert_near(&image, 124, 4, [0, 0, 255], &what("WebGL clear colour"));
        assert_near(&image, 290, 50, [255, 255, 0], &what("2D canvas"));
        assert_near(&image, 50, 200, [255, 255, 255], &what("page background"));
        assert_near(&image, 110, 50, [255, 255, 255], &what("between canvases"));
    }
}
