//! The PDF writer, checked by reading its output back with the PDF
//! reader of the renderer (hayro): text extraction through the embedded
//! fonts' ToUnicode maps, rendering against the CPU renderer, links,
//! metadata and the items drawn as images.

use rustomium_gfx::{
    Affine, BlendMode, Border, BoxShadow, Brush, Color, CornerRadii, CpuRenderer, DisplayItem,
    DisplayList, FillRule, GradientStop, Image, Insets, Point, Rect, RgbaImage, Shape, Vec2,
};
use rustomium_pdf::{Link, LinkTarget, Metadata, PdfOptions, PdfWriter};
use rustomium_renderer::pdf::PdfFile;
use rustomium_text::{FontContext, FontFamily, FontWeight, TextStyle};

const PAGE: (f32, f32) = (400.0, 300.0);

fn style(size: f32) -> TextStyle {
    TextStyle {
        families: vec![FontFamily::SansSerif],
        size,
        // The default instance (TrueType embedding).
        optical_sizing: false,
        ..TextStyle::default()
    }
}

fn text_list(fonts: &mut FontContext, lines: &[(&str, TextStyle)]) -> DisplayList {
    let mut list = DisplayList::new();
    for (i, (text, style)) in lines.iter().enumerate() {
        let shaped = fonts.shape(text, style);
        list.text(
            &shaped,
            Point::new(20.0, 40.0 + 40.0 * i as f32),
            Color::BLACK,
        );
    }
    list
}

fn write(pages: &[(&DisplayList, Vec<Link>)], meta: Metadata) -> (Vec<u8>, rustomium_pdf::Stats) {
    let mut w = PdfWriter::new(meta);
    for (list, links) in pages {
        w.add_page(PAGE, list, links, &PdfOptions::default());
    }
    let stats = w.stats();
    (w.finish(), stats)
}

fn page_text(pdf: &[u8], page: usize) -> String {
    let file = PdfFile::open(pdf.to_vec()).expect("the PDF parses");
    file.page_text(page)
        .iter()
        .map(|r| r.text.as_str())
        .collect::<Vec<_>>()
        .join("\n")
}

fn contains(haystack: &[u8], needle: &str) -> bool {
    haystack
        .windows(needle.len())
        .any(|w| w == needle.as_bytes())
}

#[test]
fn text_is_text_in_embedded_fonts() {
    let mut fonts = FontContext::bundled_only();
    let list = text_list(
        &mut fonts,
        &[
            ("Hello, printed world", style(16.0)),
            ("office ﬁle 123", style(20.0)),
        ],
    );
    let (pdf, stats) = write(&[(&list, Vec::new())], Metadata::default());
    assert_eq!(stats.rasterized, 0);
    assert!(stats.glyphs > 20);
    assert!(
        contains(&pdf, "/FontFile2"),
        "a TrueType subset is embedded"
    );
    assert!(contains(&pdf, "/ToUnicode"));
    assert!(contains(&pdf, "/CIDFontType2"));
    let text = page_text(&pdf, 0);
    assert!(text.contains("Hello, printed world"), "{text:?}");
    // Ligatures map back to their letters.
    assert!(text.contains("office"), "{text:?}");
    assert!(text.contains("123"), "{text:?}");
}

#[test]
fn variable_instances_are_type3_fonts() {
    let mut fonts = FontContext::bundled_only();
    let bold = TextStyle {
        weight: FontWeight::BOLD,
        ..style(18.0)
    };
    let list = text_list(&mut fonts, &[("Bold instance", bold)]);
    let (pdf, stats) = write(&[(&list, Vec::new())], Metadata::default());
    assert_eq!(stats.rasterized, 0);
    assert!(contains(&pdf, "/Type3"));
    assert_eq!(page_text(&pdf, 0), "Bold instance");
}

/// Installed CFF (`.otf`) fonts, at most `max` of them.
fn cff_fonts(max: usize) -> Vec<Vec<u8>> {
    let dirs = [
        "C:\\Windows\\Fonts",
        "/usr/share/fonts",
        "/System/Library/Fonts",
        "/Library/Fonts",
    ];
    let mut stack: Vec<std::path::PathBuf> = dirs.iter().map(Into::into).collect();
    let mut found = Vec::new();
    let mut seen = 0;
    while let Some(d) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&d) else {
            continue;
        };
        for e in entries.flatten() {
            seen += 1;
            if seen > 20_000 || found.len() >= max {
                return found;
            }
            let p = e.path();
            if p.is_dir() {
                stack.push(p);
            } else if p.extension().is_some_and(|x| x.eq_ignore_ascii_case("otf"))
                && let Ok(data) = std::fs::read(&p)
                && data.starts_with(b"OTTO")
                && data.len() < 8 << 20
            {
                found.push(data);
            }
        }
    }
    found
}

#[test]
fn cff_fonts_are_embedded_as_cff() {
    // The first installed CFF font that has the letters (not, say, an
    // icon font, whose "abc" falls back to a bundled TrueType font).
    let found = cff_fonts(64).into_iter().find_map(|data| {
        let mut fonts = FontContext::bundled_only();
        let families = fonts.register_font(data.clone()).ok()?;
        let style = TextStyle {
            families: vec![FontFamily::Named(families.first()?.as_str().into())],
            ..style(18.0)
        };
        let shaped = fonts.shape("abc", &style);
        shaped
            .runs
            .iter()
            .all(|r| {
                r.font.blob().as_ref() == data.as_slice() && r.glyphs.iter().all(|g| g.id != 0)
            })
            .then_some(shaped)
    });
    let Some(shaped) = found else {
        eprintln!("no CFF font with Latin letters installed: skipped");
        return;
    };
    let mut list = DisplayList::new();
    list.text(&shaped, Point::new(20.0, 40.0), Color::BLACK);
    let (pdf, stats) = write(&[(&list, Vec::new())], Metadata::default());
    assert_eq!(stats.rasterized, 0);
    assert!(contains(&pdf, "/CIDFontType0C"), "a CFF subset is embedded");
    assert_eq!(page_text(&pdf, 0), "abc");
}

fn render_pdf(pdf: &[u8], scale: f32) -> RgbaImage {
    let file = PdfFile::open(pdf.to_vec()).expect("parses");
    file.render_page(0, scale).expect("renders")
}

fn render_list(list: &DisplayList, scale: f32) -> RgbaImage {
    CpuRenderer::new().render(
        list,
        (PAGE.0 * scale) as u32,
        (PAGE.1 * scale) as u32,
        scale,
        Color::WHITE,
    )
}

/// The fraction of pixels whose channels differ by more than `tolerance`.
fn difference(a: &RgbaImage, b: &RgbaImage, tolerance: u8) -> f64 {
    assert_eq!((a.width, a.height), (b.width, b.height));
    let mut bad = 0usize;
    for (p, q) in a
        .data
        .as_chunks::<4>()
        .0
        .iter()
        .zip(b.data.as_chunks::<4>().0)
    {
        if p.iter()
            .zip(q)
            .take(3)
            .any(|(x, y)| x.abs_diff(*y) > tolerance)
        {
            bad += 1;
        }
    }
    bad as f64 / (a.width * a.height) as f64
}

fn vector_list() -> DisplayList {
    let mut list = DisplayList::new();
    list.fill_rect(Rect::new(10.0, 10.0, 110.0, 60.0), Color::rgb(200, 30, 30));
    list.push(DisplayItem::Fill {
        shape: Shape::RoundedRect(
            Rect::new(130.0, 10.0, 230.0, 60.0),
            CornerRadii {
                top_left: 12.0,
                top_right: 12.0,
                bottom_right: 12.0,
                bottom_left: 12.0,
            },
        ),
        brush: Brush::LinearGradient {
            start: Point::new(130.0, 0.0),
            end: Point::new(230.0, 0.0),
            stops: vec![
                GradientStop::new(0.0, Color::rgb(0, 0, 255)),
                GradientStop::new(0.5, Color::rgb(0, 200, 0)),
                GradientStop::new(1.0, Color::rgb(255, 255, 0)),
            ],
        },
        rule: FillRule::NonZero,
    });
    list.push(DisplayItem::Border(Border {
        rect: Rect::new(250.0, 10.0, 380.0, 70.0),
        radii: CornerRadii::default(),
        widths: Insets {
            top: 4.0,
            right: 8.0,
            bottom: 4.0,
            left: 8.0,
        },
        colors: [
            Color::rgb(0, 0, 0),
            Color::rgb(0, 128, 0),
            Color::rgb(0, 0, 0),
            Color::rgb(0, 128, 0),
        ],
    }));
    // A clip, a transform and an opacity group.
    list.push_clip(Shape::Ellipse(Rect::new(20.0, 100.0, 180.0, 200.0)));
    list.push_transform(Affine::translate(10.0, 0.0));
    list.push(DisplayItem::PushOpacity(0.5));
    list.fill_rect(Rect::new(0.0, 90.0, 200.0, 210.0), Color::rgb(0, 0, 0));
    list.pop();
    list.pop();
    list.pop();
    list.push(DisplayItem::PushBlend(BlendMode::Multiply));
    list.fill_rect(
        Rect::new(220.0, 100.0, 300.0, 200.0),
        Color::rgb(255, 0, 255),
    );
    list.fill_rect(
        Rect::new(260.0, 120.0, 380.0, 180.0),
        Color::rgb(0, 255, 255),
    );
    list.pop();
    // An image.
    let mut px = RgbaImage::new(4, 4);
    for (i, p) in px.data.as_chunks_mut::<4>().0.iter_mut().enumerate() {
        p.copy_from_slice(&if i % 2 == 0 {
            [255, 0, 0, 255]
        } else {
            [0, 0, 255, 255]
        });
    }
    list.push(DisplayItem::Image {
        image: Image::from_rgba(px),
        dest: Rect::new(20.0, 220.0, 100.0, 300.0),
    });
    list
}

#[test]
fn vector_content_renders_like_the_display_list() {
    let list = vector_list();
    let (pdf, stats) = write(&[(&list, Vec::new())], Metadata::default());
    assert_eq!(stats.rasterized, 0);
    assert_eq!(stats.images, 1);
    assert!(contains(&pdf, "/ShadingType 2"));
    assert!(contains(&pdf, "/BM /Multiply"));
    let ours = render_list(&list, 1.0);
    let theirs = render_pdf(&pdf, 4.0 / 3.0);
    // (Antialiasing and image smoothing differ at edges.)
    let d = difference(&ours, &theirs, 40);
    assert!(d < 0.03, "{:.2}% of pixels differ", d * 100.0);
}

#[test]
fn what_pdf_cannot_draw_becomes_an_image() {
    let mut list = DisplayList::new();
    list.push(DisplayItem::BoxShadow(BoxShadow {
        rect: Rect::new(50.0, 50.0, 150.0, 150.0),
        radii: CornerRadii::default(),
        offset: Vec2::new(5.0, 5.0),
        blur: 10.0,
        spread: 0.0,
        color: Color::rgba(0, 0, 0, 160),
        inset: false,
    }));
    list.fill_rect(
        Rect::new(50.0, 50.0, 150.0, 150.0),
        Color::rgb(255, 255, 255),
    );
    let (pdf, stats) = write(&[(&list, Vec::new())], Metadata::default());
    assert_eq!(stats.rasterized, 1);
    let ours = render_list(&list, 1.0);
    let theirs = render_pdf(&pdf, 4.0 / 3.0);
    let d = difference(&ours, &theirs, 24);
    assert!(d < 0.02, "{:.2}% of pixels differ", d * 100.0);
}

#[test]
fn pages_links_and_metadata() {
    let a = vector_list();
    let b = DisplayList::new();
    let links = vec![
        Link {
            rect: Rect::new(10.0, 10.0, 110.0, 60.0),
            target: LinkTarget::Url("https://example.com/a(b)".into()),
        },
        Link {
            rect: Rect::new(10.0, 70.0, 110.0, 90.0),
            target: LinkTarget::Page(1, 50.0),
        },
    ];
    let (pdf, _) = write(
        &[(&a, links), (&b, Vec::new())],
        Metadata {
            title: "Printed — page".into(),
            subject: "https://example.com/".into(),
            created: Some(1_798_761_600),
            ..Metadata::default()
        },
    );
    let file = PdfFile::open(pdf.clone()).expect("parses");
    assert_eq!(file.page_count(), 2);
    assert_eq!(file.page_size(0), Some((300.0, 225.0)));
    assert_eq!(file.title(), Some("Printed — page"));
    assert!(contains(&pdf, "/URI (https://example.com/a\\(b\\))"));
    assert!(contains(&pdf, "/Dest ["));
    assert!(contains(&pdf, "/CreationDate (D:20270101000000Z)"));
}
