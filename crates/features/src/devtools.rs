//! The built-in developer tools page (F12): `rustomium://devtools/`.
//!
//! A page of our own engine (HTML, CSS and JavaScript in
//! `devtools/`) with a Console and a Network panel. It speaks the Chrome
//! DevTools Protocol to the browser through the host bridge
//! (`window.rustomium.postMessage` / `onmessage`), which the browser
//! enables only in the renderer of a developer tools window and connects
//! to an in-process client of the protocol hub attached to the inspected
//! tab (`rustomium_devtools::Hub::connect_local`). The page never learns
//! or chooses which tab it inspects: the browser decides when it opens
//! the window. Messages are batched both ways: the page posts an array of
//! commands, the browser delivers an array of replies and events.

/// The page's URL (the browser adds `?tab=<id>` for display only).
pub const DEVTOOLS_URL: &str = "rustomium://devtools/";

const HTML: &str = include_str!("devtools/devtools.html");
const CSS: &str = include_str!("devtools/devtools.css");
const JS: &str = include_str!("devtools/devtools.js");

/// The URL of the developer tools of tab `tab`.
pub fn devtools_url(tab: u64) -> String {
    format!("{DEVTOOLS_URL}?tab={tab}")
}

/// Whether `url` is the developer tools page.
pub fn is_devtools_url(url: &str) -> bool {
    url.starts_with(DEVTOOLS_URL) || url == "rustomium://devtools"
}

/// The page (one document: the style sheet and the script are inline).
pub fn devtools_page() -> String {
    HTML.replace("/*STYLE*/", CSS).replace("/*SCRIPT*/", JS)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn page_and_urls() {
        let page = devtools_page();
        assert!(page.starts_with("<!doctype html>"));
        assert!(page.contains("id=\"console-input\""));
        assert!(page.contains("Network.enable"));
        assert!(!page.contains("/*SCRIPT*/") && !page.contains("/*STYLE*/"));
        // The script and the style sheet cannot end their elements early.
        assert!(!JS.contains("</script") && !CSS.contains("</style"));
        // Nothing is loaded from elsewhere.
        assert!(!page.contains("src=\"http") && !page.contains("href=\"http"));
        assert_eq!(devtools_url(7), "rustomium://devtools/?tab=7");
        assert!(is_devtools_url(&devtools_url(7)));
        assert!(is_devtools_url("rustomium://devtools"));
        assert!(!is_devtools_url("rustomium://devtoolsx/"));
        assert!(!is_devtools_url("https://devtools/"));
    }
}
