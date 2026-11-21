//! An application UI written in HTML: served from a custom `app://`
//! scheme, calling a Rust function from JavaScript and receiving a message
//! pushed by the host. Runs headless and saves `app_ui.png`.
//!
//! ```sh
//! cargo run -p rustomium-webview --example app_ui
//! ```

use std::time::Duration;

use rustomium_webview::serde_json::{Value, json};
use rustomium_webview::{SchemeResponse, WebView, WebViewEvent, WebViewOptions};

const INDEX: &str = r#"<!doctype html>
<html><head><title>Counter app</title><link rel=stylesheet href="style.css"></head>
<body>
  <h1>Counter</h1>
  <p>Sum from Rust: <b id=sum>…</b></p>
  <p>Host says: <b id=news>(nothing yet)</b></p>
  <script>
    // Call the Rust handler "add"; the promise resolves with its result.
    rustomium.invoke("add", { a: 20, b: 22 })
      .then(r => { sum.textContent = r; rustomium.postMessage({ shown: r }); })
      .catch(e => { sum.textContent = "error: " + e.message; });
    // Messages pushed by the host with WebView::post_message.
    rustomium.onmessage = (e) => { news.textContent = e.data.text; };
  </script>
</body></html>"#;

const STYLE: &str = "body { font: 18px sans-serif; margin: 32px; background: #f4f7fb }
h1 { color: #2b5797 } b { color: #b03060 }";

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut view = WebView::new(WebViewOptions {
        size: (480.0, 240.0),
        ..WebViewOptions::default()
    })?;

    // Bundled assets: in a real app, `include_bytes!` files or a directory.
    view.register_scheme("app", |request| match request.path().as_str() {
        "/" | "/index.html" => SchemeResponse::file("index.html", INDEX),
        "/style.css" => SchemeResponse::file("style.css", STYLE),
        _ => SchemeResponse::not_found(),
    })?;

    // A host function. Page input is untrusted: validate it.
    view.register_handler("add", |args: Value| {
        let a = args["a"].as_i64().ok_or("a must be an integer")?;
        let b = args["b"].as_i64().ok_or("b must be an integer")?;
        Ok(json!(a + b))
    });

    view.load_url("app://bundle/index.html")?;
    view.wait_until_loaded(Duration::from_secs(10))?;

    // Wait for the page's message, then answer with one of our own.
    let mut got = None;
    for _ in 0..100 {
        for event in view.wait_events(Duration::from_millis(50)) {
            if let WebViewEvent::Message { data, url } = event {
                println!("page {url} sent {data}");
                got = Some(data);
            }
        }
        if got.is_some() {
            break;
        }
    }
    view.post_message(&json!({ "text": "hello from Rust" }))?;
    let news = view.evaluate_js_blocking("news.textContent", Duration::from_secs(5))?;
    println!("the page now shows: {news}");

    // Let the page repaint, then save a picture.
    let _ = view.wait_events(Duration::from_millis(300));
    view.render_to_pixels().save_png("app_ui.png")?;
    println!("wrote app_ui.png ({})", view.title());
    Ok(())
}
