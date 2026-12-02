//! Renders an HTML file to a PNG with the real pipeline:
//! HTML parser → DOM → cascade (UA + `<style>` sheets) → layout → paint → CPU raster.
//!
//! ```text
//! cargo run -p rustomium-paint --example render_html -- page.html out.png [width] [--system-fonts] [--height N] [--dump]
//! ```
//!
//! `--dump` prints the fragment tree (for debugging layout). `--repeat N`
//! runs parse, style, layout and paint N times (for profiling).
//!
//! ```text
//! ```
//!
//! External resources (`<link rel=stylesheet>`, images) are not loaded.

use std::process::ExitCode;

use rustomium_dom::{Dom, ParseOptions};
use rustomium_gfx::{Color, CpuRenderer};
use rustomium_layout::Size;
use rustomium_style::Stylist;
use rustomium_style::computed::{ColorScheme, Device};
use rustomium_text::{FontContext, FontSource};

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let (Some(input), Some(output)) = (args.first(), args.get(1)) else {
        eprintln!("usage: render_html <in.html> <out.png> [width] [--system-fonts]");
        return ExitCode::FAILURE;
    };
    let width: f32 = args.get(2).and_then(|w| w.parse().ok()).unwrap_or(800.0);
    let system_fonts = args.iter().any(|a| a == "--system-fonts");
    let max_height: f32 = args
        .iter()
        .position(|a| a == "--height")
        .and_then(|i| args.get(i + 1))
        .and_then(|h| h.parse().ok())
        .unwrap_or(8000.0);

    let html = match std::fs::read_to_string(input) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("render_html: cannot read {input}: {e}");
            return ExitCode::FAILURE;
        }
    };

    let repeat: usize = args
        .iter()
        .position(|a| a == "--repeat")
        .and_then(|i| args.get(i + 1))
        .and_then(|n| n.parse().ok())
        .unwrap_or(1);
    for _ in 1..repeat {
        let (dom, document) = Dom::parse_html(&html, ParseOptions::default());
        let device = Device {
            viewport_width: width,
            viewport_height: 600.0,
            device_pixel_ratio: 1.0,
            color_scheme: ColorScheme::Light,
        };
        let styles = Stylist::new().resolve(&dom, document, &device);
        let mut fonts = FontContext::new(if system_fonts {
            FontSource::System
        } else {
            FontSource::BundledOnly
        });
        let size = Size {
            width,
            height: 600.0,
        };
        let tree = rustomium_layout::layout(&dom, document, &styles, &mut fonts, size);
        std::hint::black_box(rustomium_paint::paint(&tree));
    }

    let t0 = std::time::Instant::now();
    let (dom, document) = Dom::parse_html(&html, ParseOptions::default());
    let t_parse = t0.elapsed();
    let t0 = std::time::Instant::now();
    let device = Device {
        viewport_width: width,
        viewport_height: 600.0,
        device_pixel_ratio: 1.0,
        color_scheme: ColorScheme::Light,
    };
    let styles = Stylist::new().resolve(&dom, document, &device);
    let t_style = t0.elapsed();
    let mut fonts = FontContext::new(if system_fonts {
        FontSource::System
    } else {
        FontSource::BundledOnly
    });
    let t0 = std::time::Instant::now();
    let tree = rustomium_layout::layout(
        &dom,
        document,
        &styles,
        &mut fonts,
        Size {
            width,
            height: 600.0,
        },
    );
    let t_layout = t0.elapsed();
    if args.iter().any(|a| a == "--dump") {
        print!("{}", tree.dump(&dom));
    }
    let t0 = std::time::Instant::now();
    let list = rustomium_paint::paint(&tree);
    let height = tree
        .document_size()
        .height
        .clamp(600.0_f32.min(max_height), max_height)
        .ceil() as u32;
    let t_paint = t0.elapsed();
    let image = CpuRenderer::new().render(&list, width as u32, height, 1.0, Color::WHITE);
    if let Err(e) = image.save_png(output) {
        eprintln!("render_html: cannot write {output}: {e}");
        return ExitCode::FAILURE;
    }
    println!(
        "rendered {input} -> {output} ({}x{height}); parse {t_parse:?}, style {t_style:?}, layout {t_layout:?}, paint {t_paint:?}",
        width as u32
    );
    ExitCode::SUCCESS
}
