//! The built-in PDF viewer (docs/design-pdf.md) in a headless screenshot:
//! page 1 of a PDF opened from a `file:` URL is rasterized in the renderer
//! and drawn in the viewer.

use std::path::Path;
use std::time::Duration;

mod support;

/// A PDF of `pages` (content streams) of 200 × 150 pt each, written with
/// a correct cross-reference table.
fn write_pdf(pages: &[&str]) -> Vec<u8> {
    let n = pages.len();
    let kids: Vec<String> = (0..n).map(|i| format!("{} 0 R", 4 + 2 * i)).collect();
    let mut objects = vec![
        "<< /Type /Catalog /Pages 2 0 R >>".to_owned(),
        format!("<< /Type /Pages /Kids [{}] /Count {n} >>", kids.join(" ")),
        "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".to_owned(),
    ];
    for (i, content) in pages.iter().enumerate() {
        objects.push(format!(
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 200 150] /Resources << /Font << /F1 3 0 R >> >> /Contents {} 0 R >>",
            5 + 2 * i
        ));
        objects.push(format!(
            "<< /Length {} >>\nstream\n{content}\nendstream",
            content.len()
        ));
    }
    let mut out = String::from("%PDF-1.4\n");
    let mut offsets = Vec::new();
    for (i, o) in objects.iter().enumerate() {
        offsets.push(out.len());
        out.push_str(&format!("{} 0 obj\n{o}\nendobj\n", i + 1));
    }
    let xref = out.len();
    out.push_str(&format!(
        "xref\n0 {}\n0000000000 65535 f \n",
        objects.len() + 1
    ));
    for o in offsets {
        out.push_str(&format!("{o:010} 00000 n \n"));
    }
    out.push_str(&format!(
        "trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{xref}\n%%EOF\n",
        objects.len() + 1
    ));
    out.into_bytes()
}

fn screenshot(out: &Path, target: &Path) {
    let output = support::run(
        support::browser()
            .args([
                "--content-only",
                "--width",
                "400",
                "--height",
                "300",
                "--screenshot",
            ])
            .arg(out)
            .arg(target),
        Duration::from_secs(120),
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{stderr}");
}

fn pixel(image: &rustomium_gfx::RgbaImage, x: u32, y: u32) -> [u8; 4] {
    let i = ((y * image.width + x) * 4) as usize;
    image.data[i..i + 4].try_into().unwrap()
}

fn assert_near(image: &rustomium_gfx::RgbaImage, x: u32, y: u32, want: [u8; 3], what: &str) {
    let got = pixel(image, x, y);
    let close = got[..3].iter().zip(want).all(|(g, w)| g.abs_diff(w) <= 10);
    assert!(close, "{what} at ({x}, {y}): got {got:?}, want {want:?}");
}

#[test]
fn pdf_page_appears_in_headless_screenshot() {
    let _gpu = support::gpu_lock();
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join("pdf-viewer");
    std::fs::create_dir_all(&dir).unwrap();
    // Page 1: the left half red, black text on the right; page 2 blue.
    let pdf = dir.join("doc.pdf");
    std::fs::write(
        &pdf,
        write_pdf(&[
            "1 0 0 rg 0 0 100 150 re f 0 g BT /F1 20 Tf 110 70 Td (Hi) Tj ET",
            "0 0 1 rg 0 0 200 150 re f",
        ]),
    )
    .unwrap();
    let out = dir.join("page1.png");
    screenshot(&out, &pdf);
    let image = rustomium_gfx::RgbaImage::load_png(&out).unwrap();
    let what = |s: &str| format!("{s} ({})", out.display());
    // The page box: 200 × 150 pt = 266.7 × 200 CSS px, centred in 400 px,
    // 12 px from the top.
    assert_near(&image, 100, 100, [255, 0, 0], &what("red half of page 1"));
    assert_near(
        &image,
        300,
        40,
        [255, 255, 255],
        &what("white half of page 1"),
    );
    assert_near(
        &image,
        380,
        100,
        [0x52, 0x56, 0x59],
        &what("viewer background"),
    );
    assert_near(
        &image,
        200,
        6,
        [0x52, 0x56, 0x59],
        &what("gap above page 1"),
    );
    // Page 2 starts 12 px below page 1.
    assert_near(&image, 200, 240, [0, 0, 255], &what("page 2"));
    // The text "Hi" at 20 pt: some dark pixels right of the red half.
    let dark = (215..270)
        .flat_map(|x| (95..125).map(move |y| (x, y)))
        .filter(|&(x, y)| pixel(&image, x, y)[0] < 100)
        .count();
    assert!(dark > 20, "{}: text pixels {dark}", out.display());
}

#[test]
fn broken_pdf_shows_an_error_page() {
    let _gpu = support::gpu_lock();
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join("pdf-viewer");
    std::fs::create_dir_all(&dir).unwrap();
    let pdf = dir.join("broken.pdf");
    std::fs::write(&pdf, b"%PDF-1.4\n1 0 obj << /Type /Catalog >>\n%%EOF").unwrap();
    let out = dir.join("broken.png");
    screenshot(&out, &pdf);
    let image = rustomium_gfx::RgbaImage::load_png(&out).unwrap();
    // The internal error page (not the viewer's grey background).
    assert_ne!(&pixel(&image, 380, 280)[..3], &[0x52, 0x56, 0x59]);
}
