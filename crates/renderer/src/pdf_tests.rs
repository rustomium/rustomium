//! Tests of the PDF viewer on small PDFs written by the tests themselves.

use super::*;

/// Writes a PDF from object bodies (object `i + 1` is `objects[i]`) with
/// a correct cross-reference table; `trailer` adds trailer entries.
pub(crate) fn write_pdf(objects: &[Vec<u8>], trailer: &str) -> Vec<u8> {
    let mut out = b"%PDF-1.4\n%\xE2\xE3\xCF\xD3\n".to_vec();
    let mut offsets = Vec::new();
    for (i, body) in objects.iter().enumerate() {
        offsets.push(out.len());
        out.extend_from_slice(format!("{} 0 obj\n", i + 1).as_bytes());
        out.extend_from_slice(body);
        out.extend_from_slice(b"\nendobj\n");
    }
    let xref = out.len();
    out.extend_from_slice(
        format!("xref\n0 {}\n0000000000 65535 f \n", objects.len() + 1).as_bytes(),
    );
    for o in offsets {
        out.extend_from_slice(format!("{o:010} 00000 n \n").as_bytes());
    }
    out.extend_from_slice(
        format!(
            "trailer\n<< /Size {} /Root 1 0 R {trailer} >>\nstartxref\n{xref}\n%%EOF\n",
            objects.len() + 1
        )
        .as_bytes(),
    );
    out
}

fn stream(dict: &str, data: &[u8]) -> Vec<u8> {
    let mut s = format!("<< {dict} /Length {} >>\nstream\n", data.len()).into_bytes();
    s.extend_from_slice(data);
    s.extend_from_slice(b"\nendstream");
    s
}

/// A PDF with one US Letter page per content stream; the pages can use
/// Helvetica as `/F1` and the 2×2 RGB image `/Im1` (red, green, blue,
/// white).
pub(crate) fn pdf_with_pages(contents: &[&str], trailer: &str) -> Vec<u8> {
    let n = contents.len();
    let first_page = 5;
    let kids: Vec<String> = (0..n)
        .map(|i| format!("{} 0 R", first_page + 2 * i))
        .collect();
    let mut objects = vec![
        b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
        format!("<< /Type /Pages /Kids [{}] /Count {n} >>", kids.join(" ")).into_bytes(),
        b"<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica /Encoding /WinAnsiEncoding >>"
            .to_vec(),
        stream(
            "/Type /XObject /Subtype /Image /Width 2 /Height 2 /ColorSpace /DeviceRGB /BitsPerComponent 8",
            &[255, 0, 0, 0, 255, 0, 0, 0, 255, 255, 255, 255],
        ),
    ];
    for (i, c) in contents.iter().enumerate() {
        objects.push(
            format!(
                "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Resources << /Font << /F1 3 0 R >> /XObject << /Im1 4 0 R >> >> /Contents {} 0 R >>",
                first_page + 2 * i + 1
            )
            .into_bytes(),
        );
        objects.push(stream("", c.as_bytes()));
    }
    write_pdf(&objects, trailer)
}

const TEXT_PAGE: &str = "BT /F1 24 Tf 72 700 Td (Hello PDF world) Tj ET";
/// A red square: 100 pt at (100, 100) from the top left.
const VECTOR_PAGE: &str = "1 0 0 rg 100 592 100 100 re f 0 0 1 RG 4 w 300 300 m 500 500 l S";
/// The image scaled to 200 pt at (72, 72) from the top left.
const IMAGE_PAGE: &str = "q 200 0 0 200 72 520 cm /Im1 Do Q";

fn pixel(img: &RgbaImage, x: u32, y: u32) -> [u8; 4] {
    let i = ((y * img.width + x) * 4) as usize;
    img.data[i..i + 4].try_into().unwrap()
}

fn near(p: [u8; 4], want: [u8; 3]) -> bool {
    p[..3].iter().zip(want).all(|(a, b)| a.abs_diff(b) <= 24)
}

#[test]
fn routes_pdf_mime_types() {
    assert!(is_pdf_mime("application/pdf"));
    assert!(is_pdf_mime("application/x-pdf"));
    assert!(is_pdf_mime("Application/PDF"));
    assert!(!is_pdf_mime("application/octet-stream"));
    assert!(!is_pdf_mime("text/html"));
    assert!(!is_pdf_mime("application/pdfx"));
}

#[test]
fn opens_single_page_text() {
    let file = PdfFile::open(pdf_with_pages(&[TEXT_PAGE], "")).unwrap();
    assert_eq!(file.page_count(), 1);
    assert_eq!(file.page_size(0), Some((612.0, 792.0)));
    let runs = file.page_text(0);
    let text: Vec<&str> = runs.iter().map(|r| r.text.as_str()).collect();
    assert_eq!(text, ["Hello PDF world"], "{runs:?}");
    let r = &runs[0];
    assert!((r.size - 24.0).abs() < 0.5, "{r:?}");
    assert!(
        (r.x - 72.0).abs() < 0.5 && (r.y - 92.0).abs() < 0.5,
        "{r:?}"
    );
    // Helvetica at 24 pt: "Hello PDF world" is about 180 pt wide.
    assert!(r.width > 120.0 && r.width < 240.0, "{r:?}");
    // The glyphs are drawn (the standard font substitute is embedded).
    let img = file.render_page(0, 1.0).unwrap();
    assert_eq!((img.width, img.height), (612, 792));
    let dark = (72..260)
        .flat_map(|x| (80..100).map(move |y| (x, y)))
        .filter(|&(x, y)| pixel(&img, x, y)[0] < 128)
        .count();
    assert!(dark > 200, "text pixels: {dark}");
    assert!(near(pixel(&img, 400, 400), [255, 255, 255]));
}

#[test]
fn opens_multi_page() {
    let pages = [
        "BT /F1 12 Tf 72 700 Td (one) Tj ET",
        "BT /F1 12 Tf 72 700 Td (two) Tj ET",
        "BT /F1 12 Tf 72 700 Td (three) Tj ET",
    ];
    let file = PdfFile::open(pdf_with_pages(&pages, "")).unwrap();
    assert_eq!(file.page_count(), 3);
    for (i, want) in ["one", "two", "three"].iter().enumerate() {
        let runs = file.page_text(i);
        assert_eq!(runs.len(), 1);
        assert_eq!(runs[0].text, *want);
    }
    assert!(file.page_text(3).is_empty());
    assert!(file.render_page(3, 1.0).is_none());
}

#[test]
fn renders_vector_graphics() {
    let file = PdfFile::open(pdf_with_pages(&[VECTOR_PAGE], "")).unwrap();
    let img = file.render_page(0, 2.0).unwrap();
    assert_eq!((img.width, img.height), (1224, 1584));
    assert!(
        near(pixel(&img, 300, 300), [255, 0, 0]),
        "{:?}",
        pixel(&img, 300, 300)
    );
    assert!(near(pixel(&img, 190, 300), [255, 255, 255]));
    // The blue line from (300, 492) to (500, 292), top-left points.
    assert!(
        near(pixel(&img, 800, 784), [0, 0, 255]),
        "{:?}",
        pixel(&img, 800, 784)
    );
}

#[test]
fn renders_images() {
    let file = PdfFile::open(pdf_with_pages(&[IMAGE_PAGE], "")).unwrap();
    let img = file.render_page(0, 1.0).unwrap();
    // Top left quarter red, top right green, bottom left blue.
    assert!(
        near(pixel(&img, 100, 100), [255, 0, 0]),
        "{:?}",
        pixel(&img, 100, 100)
    );
    assert!(
        near(pixel(&img, 240, 100), [0, 255, 0]),
        "{:?}",
        pixel(&img, 240, 100)
    );
    assert!(
        near(pixel(&img, 100, 240), [0, 0, 255]),
        "{:?}",
        pixel(&img, 100, 240)
    );
    assert!(near(pixel(&img, 240, 240), [255, 255, 255]));
}

#[test]
fn reports_password_protection() {
    // Standard security handler (RC4, revision 2) whose /U entry does not
    // match the empty user password.
    let o = "<".to_owned() + &"4F".repeat(32) + ">";
    let u = "<".to_owned() + &"A5".repeat(32) + ">";
    let trailer = "/Encrypt 4 0 R /ID [<00112233445566778899AABBCCDDEEFF> <00112233445566778899AABBCCDDEEFF>]";
    let mut objects = vec![
        b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
        b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec(),
        b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] >>".to_vec(),
    ];
    objects.push(format!("<< /Filter /Standard /V 1 /R 2 /O {o} /U {u} /P -4 >>").into_bytes());
    let pdf = write_pdf(&objects, trailer);
    let err = PdfFile::open(pdf).unwrap_err();
    assert_eq!(err, PdfError::PasswordProtected);
}

#[test]
fn rejects_malformed_files() {
    for bytes in [
        b"".to_vec(),
        b"%PDF-1.4\n".to_vec(),
        b"%PDF-1.7\n1 0 obj << /Type /Catalog /Pages 9 0 R >> endobj\ntrailer << /Root 1 0 R >>\n%%EOF".to_vec(),
        b"<html>not a pdf</html>".to_vec(),
        vec![0xFF; 4096],
    ] {
        assert!(PdfFile::open(bytes).is_err());
    }
    assert_eq!(
        PdfFile::open(vec![0; MAX_PDF_BYTES + 1]).unwrap_err(),
        PdfError::TooLarge
    );
}

#[test]
fn survives_truncated_and_corrupted_files() {
    let pdf = pdf_with_pages(&[TEXT_PAGE, VECTOR_PAGE, IMAGE_PAGE], "");
    let mut opened = 0;
    for len in (0..pdf.len()).step_by(7) {
        if let Ok(file) = PdfFile::open(pdf[..len].to_vec()) {
            opened += 1;
            for i in 0..file.page_count() {
                let _ = file.render_page(i, 0.25);
                let _ = file.page_text(i);
            }
        }
    }
    // hayro repairs files whose cross-reference table is cut off.
    assert!(opened > 0);
    // Flipped bytes.
    let mut seed = 0x2545_F491_u32;
    for _ in 0..40 {
        let mut bad = pdf.clone();
        for _ in 0..8 {
            seed ^= seed << 13;
            seed ^= seed >> 17;
            seed ^= seed << 5;
            let i = seed as usize % bad.len();
            bad[i] = (seed >> 24) as u8;
        }
        if let Ok(file) = PdfFile::open(bad) {
            for i in 0..file.page_count() {
                let _ = file.render_page(i, 0.25);
                let _ = file.page_text(i);
            }
        }
    }
}

#[test]
fn reads_metadata_titles() {
    assert_eq!(decode_text_string(b"Plain"), "Plain");
    assert_eq!(decode_text_string(b"\xFE\xFF\x00H\x00i"), "Hi");
    assert_eq!(decode_text_string(b"\xEF\xBB\xBFcaf\xC3\xA9"), "café");
    let mut objects = vec![
        b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
        b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec(),
        b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 200 100] >>".to_vec(),
    ];
    objects.push(b"<< /Title (Quarterly <Report>) >>".to_vec());
    let file = PdfFile::open(write_pdf(&objects, "/Info 4 0 R")).unwrap();
    assert_eq!(file.title(), Some("Quarterly <Report>"));
    assert_eq!(file.page_size(0), Some((200.0, 100.0)));
    assert_eq!(
        display_name(&file, "https://a.test/x.pdf"),
        "Quarterly <Report>"
    );
}

#[test]
fn builds_the_viewer_page() {
    let file = PdfFile::open(pdf_with_pages(&[TEXT_PAGE, VECTOR_PAGE], "")).unwrap();
    let mut fonts = FontContext::bundled_only();
    let html = viewer_html(
        &file,
        "https://a.test/docs/My%20File.pdf?x=1",
        &mut fonts,
        None,
    );
    assert!(html.contains("<title>My File.pdf</title>"), "{html}");
    assert_eq!(html.matches("<canvas data-pdf-page=").count(), 2);
    assert!(html.contains("id=page2"));
    assert!(html.contains("width:calc(var(--z)*816.00px);height:calc(var(--z)*1056.00px)"));
    assert!(html.contains(">Hello PDF world</span>"));
    assert!(!html.contains("<script"));
}

#[test]
fn renders_pages_near_the_viewport_only() {
    let file = PdfFile::open(pdf_with_pages(&[VECTOR_PAGE, IMAGE_PAGE], "")).unwrap();
    let view = PdfView::new(file);
    view.set_vector(false);
    let (w, h) = (816.0, 1056.0);
    // Nothing near: placeholders, nothing rendered.
    let a = view.page_content(0, w, h, 1.0).unwrap();
    assert!(matches!(a.items(), [DisplayItem::Fill { .. }]));
    assert_eq!(view.rasters_held(), 0);
    let near: HashSet<usize> = [0].into_iter().collect();
    assert!(view.needs_render(&near, 1.0));
    view.set_near(near.clone());
    let b = view.page_content(0, w, h, 1.0).unwrap();
    let DisplayItem::Image { image, dest } = &b.items()[0] else {
        panic!("{:?}", b.items());
    };
    assert_eq!((image.width(), image.height()), (816, 1056));
    assert_eq!(*dest, Rect::new(0.0, 0.0, w, h));
    assert!(!view.needs_render(&near, 1.0));
    // The same list again (the paint cache compares pointers).
    let c = view.page_content(0, w, h, 1.0).unwrap();
    assert!(Arc::ptr_eq(&b, &c));
    // Page 2 is not near: still a placeholder.
    let d = view.page_content(1, w, h, 1.0).unwrap();
    assert!(matches!(d.items(), [DisplayItem::Fill { .. }]));
    // Zooming in re-renders at the new scale.
    view.set_zoom(2.0);
    assert!(view.needs_render(&near, 1.0));
    let e = view.page_content(0, 2.0 * w, 2.0 * h, 1.0).unwrap();
    let DisplayItem::Image { image, .. } = &e.items()[0] else {
        panic!()
    };
    assert_eq!(image.width(), 1632);
    assert_eq!(view.set_zoom(100.0), MAX_ZOOM);
    assert!(view.page_content(7, w, h, 1.0).is_none());
}

#[test]
fn builds_the_framed_viewer_page_with_a_toolbar() {
    let file = PdfFile::open(pdf_with_pages(&[TEXT_PAGE, VECTOR_PAGE], "")).unwrap();
    let mut fonts = FontContext::bundled_only();
    let html = viewer_html(&file, "https://a.test/x.pdf", &mut fonts, Some("t0k\"en"));
    assert!(
        html.contains("<html style=\"--z:1\" data-pdf-viewer=\"t0k&quot;en\">"),
        "{html}"
    );
    for cmd in ["prev", "next", "zoom-out", "zoom-in", "fit", "download"] {
        assert!(html.contains(&format!("data-pdf-cmd={cmd} ")), "{cmd}");
    }
    assert!(html.contains("<span id=pdf-page>1</span> / 2"));
    assert!(html.contains("id=pdf-zoom>100%<"));
    // The pages start below the toolbar.
    assert!(html.contains(&format!("padding:{}px 0 0", TOOLBAR_HEIGHT + PAGE_GAP)));
    assert!(!html.contains("<script"));
    // The tab's viewer has none.
    let plain = viewer_html(&file, "https://a.test/x.pdf", &mut fonts, None);
    assert!(!plain.contains("data-pdf-cmd") && !plain.contains("data-pdf-viewer"));
}

#[test]
fn framed_view_geometry_accounts_for_the_toolbar() {
    let file = PdfFile::open(pdf_with_pages(&[TEXT_PAGE, TEXT_PAGE], "")).unwrap();
    let view = PdfView::embedded(file, "t".into());
    assert_eq!(view.toolbar_height(), TOOLBAR_HEIGHT);
    assert_eq!(view.page_top(0), TOOLBAR_HEIGHT + PAGE_GAP);
    assert_eq!(view.page_scroll(0), 0.0);
    assert_eq!(view.page_scroll(1), 1056.0 + PAGE_GAP);
    assert_eq!(
        view.document_height(),
        TOOLBAR_HEIGHT + 2.0 * (1056.0 + PAGE_GAP) + PAGE_GAP
    );
    assert_eq!(view.current_page(0.0, 300.0), 1);
    assert_eq!(view.current_page(view.page_scroll(1), 300.0), 2);
    assert!(view.set_shown(2, 1.0));
    assert!(!view.set_shown(2, 1.0));
}

/// A viewer document (a frame's) with `token`, at `url`.
fn framed_doc(dom: &mut rustomium_dom::Dom, token: &str, url: &str) -> rustomium_dom::NodeId {
    let doc = rustomium_dom::parse_document(
        dom,
        &format!("<html data-pdf-viewer={token}><body>"),
        rustomium_dom::ParseOptions::default(),
    );
    dom.document_data_mut(doc).unwrap().url = Some(url.into());
    doc
}

#[test]
fn framed_views_bind_to_their_viewer_document_only() {
    let open = || PdfFile::open(pdf_with_pages(&[TEXT_PAGE], "")).unwrap();
    let mut dom = rustomium_dom::Dom::new();
    let mut frames = PdfFrames::default();
    let url = "https://a.test/x.pdf";
    let view = Rc::new(PdfView::embedded(open(), "abc".into()));
    frames.expect(url.into(), view.clone());
    // A document with another token, or the token at another URL: no.
    let other = framed_doc(&mut dom, "xyz", url);
    assert!(frames.view_for(&dom, other).is_none());
    let forged = framed_doc(&mut dom, "abc", "https://a.test/page.html");
    assert!(frames.view_for(&dom, forged).is_none());
    // The viewer document: bound, and found again.
    let doc = framed_doc(&mut dom, "abc", url);
    assert!(Rc::ptr_eq(&frames.view_for(&dom, doc).unwrap(), &view));
    assert!(Rc::ptr_eq(&frames.bound(&dom, doc).unwrap(), &view));
    assert_eq!(frames.bound_count(), 1);
    // The binding is used once: another document with the same token and
    // URL gets nothing.
    let copy = framed_doc(&mut dom, "abc", url);
    assert!(frames.view_for(&dom, copy).is_none());
    // A document without the token (its root changed) is no viewer.
    let root = dom.document_element(doc).unwrap();
    dom.remove_attribute(root, "data-pdf-viewer");
    assert!(frames.bound(&dom, doc).is_none());
    frames.prune(&dom);
    assert_eq!(frames.bound_count(), 0);
    assert_ne!(new_token(), new_token());
}

/// A one-page US Letter PDF with `resources` (a dictionary body) and
/// `content`.
fn pdf_with_resources(content: &str, resources: &str) -> Vec<u8> {
    pdf_with_objects(content, resources, &[])
}

/// [`pdf_with_resources`] with more objects (numbered from 5).
fn pdf_with_objects(content: &str, resources: &str, extra: &[Vec<u8>]) -> Vec<u8> {
    let mut objects = vec![
        b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
        b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec(),
        format!(
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Resources << {resources} >> /Contents 4 0 R >>"
        )
        .into_bytes(),
        stream("", content.as_bytes()),
    ];
    objects.extend_from_slice(extra);
    write_pdf(&objects, "")
}

/// A page with a luminosity soft mask (a white-to-black gradient, object 5)
/// over a red square and blue text.
fn soft_mask_pdf() -> Vec<u8> {
    pdf_with_objects(
        "q /Masked gs 1 0 0 rg 100 400 400 300 re f 0 0 1 rg BT /F1 40 Tf 120 300 Td (Masked) Tj ET Q",
        "/Font << /F1 << /Type /Font /Subtype /Type1 /BaseFont /Helvetica >> >>          /ExtGState << /Masked << /SMask << /S /Luminosity /G 5 0 R >> >> >>",
        &[stream(
            "/Type /XObject /Subtype /Form /BBox [0 0 612 792]              /Group << /S /Transparency /CS /DeviceRGB >>              /Resources << /Shading << /Sh << /ShadingType 2 /ColorSpace /DeviceGray /Coords [100 0 500 0]              /Function << /FunctionType 2 /Domain [0 1] /C0 [1] /C1 [0] /N 1 >> /Extend [true true] >> >> >>",
            b"/Sh sh",
        )],
    )
}

const SHADING_RESOURCES: &str = "/Font << /F1 << /Type /Font /Subtype /Type1 /BaseFont /Helvetica >> >> \
    /Shading << /Sh1 << /ShadingType 2 /ColorSpace /DeviceRGB /Coords [100 0 500 0] \
    /Function << /FunctionType 2 /Domain [0 1] /C0 [1 0 0] /C1 [0 0 1] /N 1 >> /Extend [true true] >> \
    /Sh2 << /ShadingType 3 /ColorSpace /DeviceRGB /Coords [400 200 0 400 200 80] \
    /Function << /FunctionType 2 /Domain [0 1] /C0 [1 1 0] /C1 [0 0.5 0] /N 1 >> /Extend [true true] >> >> \
    /ExtGState << /Half << /ca 0.5 /CA 0.5 >> /Mul << /BM /Multiply >> >>";
/// A clipped axial shading, a radial one, a half-transparent fill and a
/// dashed stroke, and text.
const SHADING_PAGE: &str = "q 50 450 300 300 re W n /Sh1 sh Q \
    q 300 100 200 200 re W n /Sh2 sh Q \
    q /Half gs 0 1 0 rg 200 300 200 100 re f Q \
    q 0 0 0 RG 3 w [12 6] 0 d 50 80 m 560 80 l S Q \
    BT /F1 30 Tf 60 400 Td (Vector text) Tj ET";

/// A red page clipped to a ring: two nested rectangles, even-odd.
const EVEN_ODD_CLIP_PAGE: &str =
    "q 100 400 300 300 re 150 450 200 200 re W* n 1 0 0 rg 0 0 612 792 re f Q";

/// Separable and non-separable blend modes on fills, a stroke, text and
/// a transparency group (object 5) blended as a whole.
fn blend_pdf() -> Vec<u8> {
    pdf_with_objects(
        "0 1 0 rg 50 450 500 100 re f 0 0 1 rg 50 250 500 100 re f          q /Mul gs 1 0 0 rg 100 200 60 450 re f Q          q /Scr gs 1 0 0 rg 180 200 60 450 re f Q          q /Dif gs 1 1 0 rg 260 200 60 450 re f Q          q /Lum gs 0.9 0.8 0.2 rg 340 200 60 450 re f Q          q /Hue gs 1 0 1 rg 420 200 60 450 re f Q          q /Half gs 1 0.5 0 RG 10 w 60 150 m 540 150 l S Q          q /Ovl gs 0.5 0.5 0.5 rg BT /F1 60 Tf 60 470 Td (Blend) Tj ET Q          q /Mul gs /G Do Q",
        "/Font << /F1 << /Type /Font /Subtype /Type1 /BaseFont /Helvetica >> >>          /XObject << /G 5 0 R >>          /ExtGState << /Mul << /BM /Multiply >> /Scr << /BM /Screen >> /Dif << /BM /Difference >>          /Lum << /BM /Luminosity >> /Hue << /BM /Hue >> /Ovl << /BM /Overlay >>          /Half << /CA 0.5 /BM /ColorBurn >> >>",
        &[stream(
            "/Type /XObject /Subtype /Form /BBox [0 0 612 792] /Group << /S /Transparency >>",
            b"1 0 0 rg 450 300 100 100 re f 0 0 1 rg 500 350 100 100 re f",
        )],
    )
}

/// Tiling patterns (objects 5–7): a coloured 20 pt cell (red and blue
/// squares) filling a rectangle, a stroke and an area smaller than a cell;
/// an uncoloured (`PaintType` 2) rotated triangle cell painted green; a
/// coloured cell scaled up 3× with a gap between cells.
fn tiling_pdf() -> Vec<u8> {
    pdf_with_objects(
        "/Pattern cs /P1 scn 50 450 250 250 re f          /PCS cs 0 0.6 0 /P2 scn 320 450 240 250 re f          /Pattern CS /P1 SCN 12 w 60 120 m 540 320 l S          /Pattern cs /P1 scn 300 60 15 15 re f          /Pattern cs /P3 scn 60 340 480 90 re f",
        "/Pattern << /P1 5 0 R /P2 6 0 R /P3 7 0 R >> /ColorSpace << /PCS [/Pattern /DeviceRGB] >>",
        &tiling_patterns(),
    )
}

fn tiling_patterns() -> [Vec<u8>; 3] {
    [
        stream(
            "/Type /Pattern /PatternType 1 /PaintType 1 /TilingType 1 /BBox [0 0 20 20]              /XStep 20 /YStep 20 /Resources << >>",
            b"1 0 0 rg 0 0 10 10 re f 0 0 1 rg 10 10 10 10 re f",
        ),
        stream(
            "/Type /Pattern /PatternType 1 /PaintType 2 /TilingType 1 /BBox [0 0 12 12]              /XStep 16 /YStep 16 /Matrix [0.866 0.5 -0.5 0.866 0 0] /Resources << >>",
            b"0 0 m 12 6 l 0 12 l f",
        ),
        stream(
            "/Type /Pattern /PatternType 1 /PaintType 1 /TilingType 1 /BBox [0 0 8 8]              /XStep 10 /YStep 10 /Matrix [3 0 0 3 0 0] /Resources << >>",
            b"1 0.5 0 rg 4 4 m 8 4 l 4 8 l h f 0 0.5 1 rg 0 0 4 4 re f",
        ),
    ]
}

/// Stencil masks (an 8×8 ring, object 8) painted with a tiling pattern
/// and with an axial shading pattern.
fn pattern_stencil_pdf() -> Vec<u8> {
    let [p1, p2, p3] = tiling_patterns();
    pdf_with_objects(
        "/Pattern cs /P1 scn q 200 0 0 200 80 480 cm /M Do Q          /Pattern cs /S1 scn q 200 0 0 200 330 480 cm /M Do Q          /PCS cs 0.8 0 0.4 /P2 scn q 300 0 0 150 150 200 cm /M Do Q",
        "/Pattern << /P1 5 0 R /P2 6 0 R /P3 7 0 R /S1 << /PatternType 2 /Shading << /ShadingType 2          /ColorSpace /DeviceRGB /Coords [330 0 530 0] /Function << /FunctionType 2 /Domain [0 1]          /C0 [1 0 0] /C1 [0 0 1] /N 1 >> /Extend [true true] >> >> >>          /ColorSpace << /PCS [/Pattern /DeviceRGB] >> /XObject << /M 8 0 R >>",
        &[
            p1,
            p2,
            p3,
            stream(
                "/Type /XObject /Subtype /Image /Width 8 /Height 8 /ImageMask true                  /BitsPerComponent 1 /Decode [1 0] /Filter /ASCIIHexDecode",
                b"FF81BDA5A5BD81FF>",
            ),
        ],
    )
}

/// Page `i` rasterized by hayro (the reference our rendering is compared
/// with; hayro is a dev-dependency only).
fn hayro_raster(file: &PdfFile, i: usize, scale: f32) -> RgbaImage {
    let page = &file.pdf.pages()[i];
    let cache = hayro::RenderCache::new();
    let pixmap = hayro::render(
        page,
        &cache,
        &InterpreterSettings::default(),
        &hayro::RenderSettings::default(),
        &hayro::PixmapSettings {
            x_scale: scale,
            y_scale: scale,
            bg_color: hayro::vello_cpu::color::palette::css::WHITE,
        },
    );
    let (width, height) = (u32::from(pixmap.width()), u32::from(pixmap.height()));
    RgbaImage {
        width,
        height,
        data: pixmap.take_rgba8(hayro::vello_cpu::peniko::ImageAlphaType::AlphaPremultiplied),
    }
}

/// The page as vectors drawn by our CPU renderer next to hayro's raster.
fn vector_vs_raster(pdf: Vec<u8>, scale: f32) -> (RgbaImage, RgbaImage) {
    let file = PdfFile::open(pdf).unwrap();
    let raster = hayro_raster(&file, 0, scale);
    let rec = file.record_page(0, scale, &mut Default::default()).unwrap();
    let vector = rustomium_gfx::CpuRenderer::new().render(
        &rec.list,
        raster.width,
        raster.height,
        1.0,
        Color::WHITE,
    );
    (raster, vector)
}

#[test]
fn vector_pages_match_the_raster() {
    for (what, pdf) in [
        ("text", pdf_with_pages(&[TEXT_PAGE], "")),
        ("vector", pdf_with_pages(&[VECTOR_PAGE], "")),
        ("image", pdf_with_pages(&[IMAGE_PAGE], "")),
        (
            "shading",
            pdf_with_resources(SHADING_PAGE, SHADING_RESOURCES),
        ),
        ("soft mask", soft_mask_pdf()),
        ("even-odd clip", pdf_with_pages(&[EVEN_ODD_CLIP_PAGE], "")),
        ("blend modes", blend_pdf()),
        ("tiling patterns", tiling_pdf()),
        ("pattern stencils", pattern_stencil_pdf()),
    ] {
        for scale in [1.0, 2.0] {
            let (raster, vector) = vector_vs_raster(pdf.clone(), scale);
            let diff = raster.compare(&vector, 64).unwrap();
            eprintln!(
                "{what} at {scale}: {diff:?} ({:.4}%)",
                diff.differing_fraction() * 100.0
            );
            assert!(
                diff.differing_fraction() < 0.005,
                "{what} at {scale}: {diff:?}"
            );
        }
    }
}

/// Even-odd clips of several subpaths are recorded with their rule.
#[test]
fn even_odd_clips_are_recorded() {
    let file = PdfFile::open(pdf_with_pages(&[EVEN_ODD_CLIP_PAGE], "")).unwrap();
    let rec = file.record_page(0, 1.0, &mut Default::default()).unwrap();
    assert!(
        rec.list
            .items()
            .iter()
            .any(|i| matches!(i, DisplayItem::PushClip(Shape::Path(_), FillRule::EvenOdd)))
    );
    let img = rustomium_gfx::CpuRenderer::new().render(&rec.list, 612, 792, 1.0, Color::WHITE);
    // Inside the ring red, in its hole and outside white.
    assert!(near(pixel(&img, 120, 200), [255, 0, 0]));
    assert!(near(pixel(&img, 250, 250), [255, 255, 255]));
    assert!(near(pixel(&img, 50, 50), [255, 255, 255]));
}

/// Blend modes are recorded as blend groups (one per fill or stroke,
/// around a transparency group's opacity group), inside the page's
/// isolated group.
#[test]
fn blend_modes_are_recorded() {
    let file = PdfFile::open(blend_pdf()).unwrap();
    let rec = file.record_page(0, 1.0, &mut Default::default()).unwrap();
    let modes: Vec<rustomium_gfx::BlendMode> = rec
        .list
        .items()
        .iter()
        .filter_map(|i| match i {
            DisplayItem::PushBlend(m) => Some(*m),
            _ => None,
        })
        .collect();
    use rustomium_gfx::BlendMode as B;
    assert_eq!(
        modes,
        [
            B::Normal,
            B::Multiply,
            B::Screen,
            B::Difference,
            B::Luminosity,
            B::Hue,
            B::ColorBurn,
            B::Overlay,
            B::Multiply
        ]
    );
    let img = rustomium_gfx::CpuRenderer::new().render(&rec.list, 612, 792, 1.0, Color::WHITE);
    // Multiply: red over white stays red, over green turns black.
    assert!(near(pixel(&img, 130, 170), [255, 0, 0]));
    assert!(near(pixel(&img, 130, 330), [0, 0, 0]));
    // Screen over blue: magenta. Difference of yellow and green: red.
    assert!(near(pixel(&img, 210, 490), [255, 0, 255]));
    assert!(near(pixel(&img, 290, 300), [255, 0, 0]));
    // The page group is isolated (PDF 11.4.7): blank paper is not blended
    // with, the yellow stays yellow.
    assert!(near(pixel(&img, 290, 170), [255, 255, 0]));
}

/// Tiling patterns are recorded as their cell's image tiled under the
/// pattern matrix, coloured and uncoloured.
#[test]
fn tiling_patterns_are_recorded() {
    let file = PdfFile::open(tiling_pdf()).unwrap();
    for scale in [1.0, 2.5] {
        let rec = file.record_page(0, scale, &mut Default::default()).unwrap();
        let tiles = rec
            .list
            .items()
            .iter()
            .filter(|i| matches!(i, DisplayItem::TiledImage { .. }))
            .count();
        assert_eq!(tiles, 5, "at {scale}");
        let (w, h) = ((612.0 * scale) as u32, (792.0 * scale) as u32);
        let img = rustomium_gfx::CpuRenderer::new().render(&rec.list, w, h, 1.0, Color::WHITE);
        let at = |x: f32, y: f32| pixel(&img, (x * scale) as u32, (y * scale) as u32);
        // The coloured cell: blue at (15, 15) in a cell, red at (5, 5),
        // white at (15, 5) (page points from the top left).
        assert!(near(at(55.5, 336.5), [0, 0, 255]), "{:?}", at(55.5, 336.5));
        assert!(near(at(65.5, 326.5), [255, 0, 0]), "{:?}", at(65.5, 326.5));
        assert!(near(at(55.5, 326.5), [255, 255, 255]));
        // The uncoloured cell is painted green.
        let green = (100..340)
            .flat_map(|y| (330..550).map(move |x| (x, y)))
            .filter(|&(x, y)| near(at(x as f32, y as f32), [0, 153, 0]))
            .count();
        assert!(green > 5_000, "{green}");
    }
}

/// Stencil masks painted with a pattern: the pattern over the image's
/// area, masked by the stencil.
#[test]
fn pattern_stencils_are_recorded() {
    let file = PdfFile::open(pattern_stencil_pdf()).unwrap();
    let rec = file.record_page(0, 1.0, &mut Default::default()).unwrap();
    let masks = rec
        .list
        .items()
        .iter()
        .filter(|i| matches!(i, DisplayItem::PushMask(_)))
        .count();
    assert_eq!(masks, 3);
    let img = rustomium_gfx::CpuRenderer::new().render(&rec.list, 612, 792, 1.0, Color::WHITE);
    // The ring's outer edge shows the tiling pattern (red there), its
    // inside does not; the shading-painted ring starts red.
    assert!(
        near(pixel(&img, 85, 127), [255, 0, 0]),
        "{:?}",
        pixel(&img, 85, 127)
    );
    assert!(near(pixel(&img, 180, 212), [255, 255, 255]));
    assert!(near(pixel(&img, 335, 117), [255, 0, 0]));
    assert!(near(pixel(&img, 430, 212), [255, 255, 255]));
}

/// Our raster (a recording drawn by the CPU renderer, for pages too large
/// to keep as vectors) matches hayro's; a recording cut short keeps what
/// it drew first.
#[test]
fn our_raster_matches_hayro() {
    for pdf in [
        pdf_with_resources(SHADING_PAGE, SHADING_RESOURCES),
        tiling_pdf(),
        blend_pdf(),
    ] {
        let file = PdfFile::open(pdf).unwrap();
        let ours = file.render_page(0, 1.5).unwrap();
        let reference = hayro_raster(&file, 0, 1.5);
        let diff = reference.compare(&ours, 64).unwrap();
        assert!(diff.differing_fraction() < 0.005, "{diff:?}");
    }
    let file = PdfFile::open(pdf_with_pages(&[VECTOR_PAGE], "")).unwrap();
    let page = &file.pdf.pages()[0];
    let (rec, complete) =
        crate::pdf_vector::record_prefix(page, (612.0, 792.0), 1.0, &mut Default::default(), 3)
            .unwrap();
    assert!(!complete);
    // The page's white, its clip, and the red square of the two shapes.
    assert!(rec.list.len() <= 4, "{:?}", rec.list.items());
    let img = rustomium_gfx::CpuRenderer::new().render(&rec.list, 612, 792, 1.0, Color::WHITE);
    assert!(near(pixel(&img, 150, 150), [255, 0, 0]));
}

#[test]
fn oversize_recordings_fall_back_to_the_raster() {
    let file = PdfFile::open(pdf_with_pages(&[VECTOR_PAGE], "")).unwrap();
    assert_eq!(
        file.record_page_limited(0, 1.0, &mut Default::default(), 2)
            .err(),
        Some(crate::pdf_vector::Unsupported::TooLarge)
    );
    // The view rasterizes that page.
    let view = PdfView::new(file);
    view.set_max_items(2);
    view.set_near([0].into_iter().collect());
    let list = view.page_content(0, 816.0, 1056.0, 1.0).unwrap();
    assert!(
        matches!(list.items(), [DisplayItem::Image { .. }]),
        "{:?}",
        list.items()
    );
    assert_eq!(view.vectors_held(), 0);
}

#[test]
fn vector_pages_are_kept_across_nearby_zooms() {
    let file = PdfFile::open(pdf_with_pages(&[VECTOR_PAGE], "")).unwrap();
    let view = PdfView::new(file);
    let near: HashSet<usize> = [0].into_iter().collect();
    view.set_near(near.clone());
    let a = view.page_content(0, 816.0, 1056.0, 1.0).unwrap();
    assert!(matches!(
        a.items(),
        [
            DisplayItem::PushTransform(_),
            DisplayItem::List(_),
            DisplayItem::Pop
        ]
    ));
    assert_eq!((view.vectors_held(), view.rasters_held()), (1, 0));
    // 1.5× zoom: the same recording, scaled.
    view.set_zoom(1.5);
    assert!(!view.needs_render(&near, 1.0));
    let b = view.page_content(0, 1224.0, 1584.0, 1.0).unwrap();
    let (DisplayItem::List(la), DisplayItem::List(lb)) = (&a.items()[1], &b.items()[1]) else {
        panic!()
    };
    assert!(Arc::ptr_eq(la, lb));
    // 4×: recorded again.
    view.set_zoom(4.0);
    assert!(view.needs_render(&near, 1.0));
}

/// Time and memory per page, raster vs vector (numbers only; run with
/// `--ignored --nocapture`, in release).
#[test]
#[ignore = "measurement"]
fn measure_vector_vs_raster() {
    let mut text = String::from("BT /F1 10 Tf 12 TL 40 760 Td ");
    for i in 0..60 {
        text.push_str(&format!(
            "(Line {i:02}: the quick brown fox jumps over the lazy dog, 0123456789 ABCDEFGHIJKLMNOP) '"
        ));
    }
    text.push_str(" ET");
    for (what, pdf) in [
        ("text (60 lines)", pdf_with_pages(&[&text], "")),
        ("vector", pdf_with_pages(&[VECTOR_PAGE], "")),
        ("image", pdf_with_pages(&[IMAGE_PAGE], "")),
        (
            "shading",
            pdf_with_resources(SHADING_PAGE, SHADING_RESOURCES),
        ),
        ("soft mask", soft_mask_pdf()),
    ] {
        let file = PdfFile::open(pdf).unwrap();
        for scale in [1.333_f32, 2.667] {
            let n = 20;
            let t = std::time::Instant::now();
            let mut raster = None;
            for _ in 0..n {
                raster = Some(hayro_raster(&file, 0, scale));
            }
            let raster_ms = t.elapsed().as_secs_f64() * 1000.0 / f64::from(n);
            let raster = raster.unwrap();
            let t = std::time::Instant::now();
            let mut rec = None;
            for _ in 0..n {
                rec = Some(file.record_page(0, scale, &mut Default::default()).unwrap());
            }
            let vector_ms = t.elapsed().as_secs_f64() * 1000.0 / f64::from(n);
            let rec = rec.unwrap();
            eprintln!(
                "{what} @ {scale} px/pt: raster {raster_ms:.2} ms, {} KiB; vector {vector_ms:.2} ms, {} KiB, {} items",
                raster.data.len() / 1024,
                rec.bytes / 1024,
                rec.list.len()
            );
        }
    }
}
