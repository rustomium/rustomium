//! Loads a URL (or an HTML snippet) without a window and saves a PNG.
//!
//! ```sh
//! cargo run -p rustomium-webview --example headless_screenshot -- https://example.com out.png
//! cargo run -p rustomium-webview --example headless_screenshot -- "<h1>Hi</h1>" hi.png
//! cargo run -p rustomium-webview --example headless_screenshot -- https://example.com full.png --full-page
//! ```

use std::time::Duration;

use rustomium_webview::{WebView, WebViewEvent, WebViewOptions};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let target = args.first().map_or("https://example.com/", String::as_str);
    let output = args.get(1).map_or("screenshot.png", String::as_str);
    let full_page = args.iter().any(|a| a == "--full-page");

    let mut view = WebView::new(WebViewOptions {
        size: (1280.0, 800.0),
        ..WebViewOptions::default()
    })?;
    // A string starting with `<` is markup; anything else a URL.
    if target.trim_start().starts_with('<') {
        view.load_html(target, None)?;
    } else {
        view.load_url(target)?;
    }

    // Pump the view until the page (and its images, styles, scripts) loaded.
    if let Err(e) = view.wait_until_loaded(Duration::from_secs(30)) {
        eprintln!("warning: {e}; rendering what arrived");
    }
    for event in view.poll_events() {
        match event {
            WebViewEvent::Console { level, message } => eprintln!("[{level:?}] {message}"),
            WebViewEvent::LoadFailed { url } => eprintln!("failed to load {url}"),
            _ => {}
        }
    }

    let image = if full_page {
        view.render_document_to_pixels(16_000.0)
    } else {
        view.render_to_pixels()
    };
    image.save_png(output)?;
    println!(
        "{} \"{}\" -> {output} ({}x{})",
        view.url(),
        view.title(),
        image.width,
        image.height
    );
    Ok(())
}
