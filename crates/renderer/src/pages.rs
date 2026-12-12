//! Internal pages, rendered by our own engine: error pages, the new tab
//! page, and wrappers for non-HTML top-level resources (text, images).

use rustomium_net::NetError;

/// The scheme of internal pages.
pub const INTERNAL_SCHEME: &str = "rustomium";
/// URL of the new tab page.
pub const NEW_TAB_URL: &str = "rustomium://newtab/";

/// Escapes text for HTML content and attribute values.
pub fn escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            c => out.push(c),
        }
    }
    out
}

const STYLE: &str = "
html { color-scheme: light dark; }
body { font-family: system-ui, sans-serif; margin: 0; background: #ffffff; color: #202124; }
@media (prefers-color-scheme: dark) { body { background: #202124; color: #e8eaed; } .detail { color: #9aa0a6; } }
.box { max-width: 560px; margin: 0 auto; padding: 96px 32px 32px; }
h1 { font-size: 24px; font-weight: 500; margin: 0 0 16px; }
p { font-size: 15px; line-height: 1.5; margin: 0 0 12px; }
.detail { color: #5f6368; font-size: 13px; }
code { font-family: monospace; font-size: 13px; }
.icon { width: 48px; height: 48px; border-radius: 8px; background: #9aa0a6; margin-bottom: 32px; }
";

/// An error page for a failed navigation to `url`.
pub fn error_page(url: &str, error: &NetError) -> String {
    let host = rustomium_url::Url::parse(url)
        .ok()
        .map(|u| u.hostname())
        .filter(|h| !h.is_empty())
        .unwrap_or_else(|| url.to_owned());
    let (title, message, code) = match error {
        NetError::Connect(_) => (
            "This site can\u{2019}t be reached",
            format!(
                "{} refused to connect or could not be found.",
                escape(&host)
            ),
            "ERR_CONNECTION_FAILED",
        ),
        NetError::Tls(_) => (
            "Your connection is not private",
            format!(
                "A secure connection to {} could not be established.",
                escape(&host)
            ),
            "ERR_SSL_PROTOCOL_ERROR",
        ),
        NetError::Timeout => (
            "This site can\u{2019}t be reached",
            format!("{} took too long to respond.", escape(&host)),
            "ERR_TIMED_OUT",
        ),
        NetError::TooManyRedirects => (
            "This page isn\u{2019}t working",
            format!("{} redirected you too many times.", escape(&host)),
            "ERR_TOO_MANY_REDIRECTS",
        ),
        NetError::File(_) => (
            "Your file couldn\u{2019}t be accessed",
            "It may have been moved, edited, or deleted.".to_owned(),
            "ERR_FILE_NOT_FOUND",
        ),
        NetError::UnsupportedScheme(_) | NetError::InvalidUrl(_) => (
            "This address can\u{2019}t be opened",
            "rustOmium does not support this kind of address yet.".to_owned(),
            "ERR_UNKNOWN_URL_SCHEME",
        ),
        _ => (
            "This page isn\u{2019}t working",
            format!("{} sent an invalid response.", escape(&host)),
            "ERR_FAILED",
        ),
    };
    page(
        &host,
        title,
        &format!(
            "<p>{message}</p><p class=detail>{}</p><p class=detail><code>{code}</code></p>",
            escape(&error.to_string())
        ),
    )
}

/// An error page for an HTTP error status with an empty body.
pub fn http_error_page(url: &str, status: u16) -> String {
    let host = rustomium_url::Url::parse(url)
        .map(|u| u.hostname())
        .unwrap_or_default();
    page(
        &host,
        "This page isn\u{2019}t working",
        &format!(
            "<p>{} answered with an error.</p><p class=detail><code>HTTP ERROR {status}</code></p>",
            escape(&host)
        ),
    )
}

/// A page for a resource type we cannot display.
pub fn unsupported_type_page(url: &str, mime: &str) -> String {
    page(
        url,
        "This file can\u{2019}t be displayed",
        &format!(
            "<p>rustOmium cannot show files of type <code>{}</code> yet, and downloads are not supported yet.</p><p class=detail>{}</p>",
            escape(mime),
            escape(url)
        ),
    )
}

/// The page shown instead of a PDF that cannot be displayed.
pub fn pdf_error_page(url: &str, error: crate::pdf::PdfError) -> String {
    let (heading, detail) = error.message();
    page(
        url,
        heading,
        &format!(
            "<p>{}</p><p class=detail>{}</p>",
            escape(detail),
            escape(url)
        ),
    )
}

fn page(title: &str, heading: &str, body: &str) -> String {
    format!(
        "<!DOCTYPE html><html><head><meta charset=utf-8><title>{}</title><style>{STYLE}</style></head>\
         <body><div class=box><div class=icon></div><h1>{heading}</h1>{body}</div></body></html>",
        escape(title)
    )
}

/// The new tab page.
pub fn new_tab_page() -> String {
    format!(
        "<!DOCTYPE html><html><head><meta charset=utf-8><title>New Tab</title><style>{STYLE}
.logo {{ font-size: 40px; font-weight: 600; text-align: center; margin: 0 0 32px; letter-spacing: -1px; }}
.logo span {{ color: #c2410c; }}
ul {{ list-style: none; padding: 0; margin: 0; text-align: center; }}
li {{ display: inline-block; margin: 0 8px 12px; }}
a {{ display: inline-block; padding: 10px 16px; border-radius: 18px; background: #f1f3f4; color: #202124; text-decoration: none; font-size: 14px; }}
@media (prefers-color-scheme: dark) {{ a {{ background: #35363a; color: #e8eaed; }} }}
</style></head><body><div class=box><h1 class=logo>rust<span>O</span>mium</h1><ul>\
<li><a href=\"https://en.wikipedia.org/\">Wikipedia</a></li>\
<li><a href=\"https://news.ycombinator.com/\">Hacker News</a></li>\
<li><a href=\"https://example.com/\">example.com</a></li>\
</ul></div></body></html>"
    )
}

/// Wraps plain text in a document.
pub fn text_document(text: &str) -> String {
    format!(
        "<!DOCTYPE html><html><head><meta charset=utf-8></head><body><pre style=\"word-wrap: break-word; white-space: pre-wrap; margin: 8px;\">{}</pre></body></html>",
        escape(text)
    )
}

/// A document showing a top-level image.
pub fn image_document(url: &str) -> String {
    let name = url.rsplit('/').next().unwrap_or(url);
    format!(
        "<!DOCTYPE html><html><head><meta charset=utf-8><title>{}</title></head>\
         <body style=\"margin: 0; background: #0e0e0e; text-align: center;\"><img src=\"{}\" style=\"max-width: 100%;\"></body></html>",
        escape(name),
        escape(url)
    )
}

/// Whether the internal page at `url` runs the script in its markup:
/// the task manager (`rustomium://tasks`), whose table the browser
/// updates in place ([`crate::ToRenderer::UpdateInternalPage`]) and whose
/// rows show their tab on double-click, and the developer tools
/// (`rustomium://devtools`, an application that talks to the browser
/// through the host bridge in its own window), and the settings
/// (`rustomium://settings`), whose controls save on their own and whose
/// status messages the browser updates in place, and the print preview
/// (`rustomium://print`), whose settings ask for new previews and whose
/// previews the browser puts in place. Other internal pages are static.
pub fn runs_scripts(url: &rustomium_url::Url) -> bool {
    url.scheme() == INTERNAL_SCHEME
        && matches!(
            url.hostname().as_str(),
            "tasks" | "devtools" | "settings" | "print"
        )
}

/// The page for an internal `rustomium:` URL, or `None` if unknown.
pub fn internal_page(url: &rustomium_url::Url) -> Option<String> {
    let host = url.hostname();
    match host.as_str() {
        "newtab" => Some(new_tab_page()),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn escapes_markup() {
        assert_eq!(
            escape("<a href=\"x\">&'"),
            "&lt;a href=&quot;x&quot;&gt;&amp;&#39;"
        );
        let page = error_page("https://<evil>/", &NetError::Connect("boom".into()));
        assert!(!page.contains("<evil>"));
        assert!(page.contains("<title>"));
    }

    #[test]
    fn only_the_task_manager_and_the_devtools_run_scripts() {
        let url = |u: &str| rustomium_url::Url::parse(u).unwrap();
        assert!(runs_scripts(&url("rustomium://devtools/?tab=3")));
        assert!(runs_scripts(&url("rustomium://tasks/?sort=cpu")));
        assert!(runs_scripts(&url("rustomium://settings/")));
        assert!(runs_scripts(&url("rustomium://print/")));
        assert!(!runs_scripts(&url("rustomium://history/")));
        assert!(!runs_scripts(&url("rustomium://newtab/")));
        assert!(!runs_scripts(&url("https://tasks/")));
    }
}
