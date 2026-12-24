//! Common types, logging, tracing and task scheduling shared by all browser crates.

#![forbid(unsafe_code)]

pub mod bulk;
pub mod client_hints;
pub mod load_timing;
pub mod stats;
pub mod steps;
pub mod trace;

/// Product name shown in the UI and in the user-agent string.
pub const PRODUCT_NAME: &str = "rustOmium";

/// Version of the browser, taken from the workspace version.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

/// Returns `"<product>/<version>"`, the product token used in the user-agent string.
pub fn product_token() -> String {
    format!("{PRODUCT_NAME}/{VERSION}")
}

/// The Chrome major version advertised in the compatibility tokens of the
/// user-agent string (see [`user_agent`]). Keep it within a few releases of
/// current stable Chrome: many sites and bot-protection services serve
/// legacy or "unsupported browser" pages to old or unknown versions.
pub const COMPAT_CHROME_VERSION: u32 = 142;

/// Environment variable that replaces the whole user-agent string (for
/// testing site compatibility, or to opt out of the compatibility tokens).
pub const USER_AGENT_ENV: &str = "RUSTOMIUM_USER_AGENT";

/// Platform part of the user-agent string, as other browsers report it.
fn ua_platform() -> &'static str {
    if cfg!(target_os = "windows") {
        "Windows NT 10.0; Win64; x64"
    } else if cfg!(target_os = "macos") {
        "Macintosh; Intel Mac OS X 10_15_7"
    } else if cfg!(target_os = "android") {
        "Linux; Android 10; K"
    } else {
        "X11; Linux x86_64"
    }
}

/// The default user-agent string:
/// `Mozilla/5.0 (<platform>) AppleWebKit/537.36 (KHTML, like Gecko) rustOmium/<version> Chrome/<N>.0.0.0 Safari/537.36`.
///
/// The `AppleWebKit`/`Chrome`/`Safari` tokens are compatibility tokens (the
/// same scheme Edge, Opera, Vivaldi and Brave use): without them, sites
/// such as Google serve their legacy HTML, and bot-protection services
/// (Cloudflare, Akamai, AWS WAF) answer "browser not supported". The
/// product token stays in the string so rustOmium remains identifiable.
/// The engine implements the web platform features these tokens imply for
/// the common feature-detection paths, and pages are rendered by our own
/// engine regardless of what the server assumes.
///
/// [`USER_AGENT_ENV`] overrides the whole string when set to a non-empty
/// value without control characters.
pub fn user_agent() -> String {
    if let Ok(ua) = std::env::var(USER_AGENT_ENV) {
        let ua = ua.trim();
        if !ua.is_empty() && ua.len() <= 512 && !ua.chars().any(char::is_control) {
            return ua.to_owned();
        }
    }
    default_user_agent()
}

/// [`user_agent`] without the environment override.
pub fn default_user_agent() -> String {
    format!(
        "Mozilla/5.0 ({}) AppleWebKit/537.36 (KHTML, like Gecko) {} Chrome/{COMPAT_CHROME_VERSION}.0.0.0 Safari/537.36",
        ua_platform(),
        product_token()
    )
}

/// `navigator.platform` for this build, as other browsers report it.
pub fn navigator_platform() -> &'static str {
    if cfg!(target_os = "windows") {
        "Win32"
    } else if cfg!(target_os = "macos") {
        "MacIntel"
    } else {
        "Linux x86_64"
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_user_agent_has_product_and_compat_tokens() {
        let ua = default_user_agent();
        assert!(ua.starts_with("Mozilla/5.0 ("));
        assert!(ua.contains(&product_token()));
        assert!(ua.contains("AppleWebKit/537.36 (KHTML, like Gecko)"));
        assert!(ua.contains(&format!("Chrome/{COMPAT_CHROME_VERSION}.0.0.0")));
        assert!(ua.ends_with("Safari/537.36"));
    }

    #[test]
    fn product_token_contains_name_and_version() {
        assert_eq!(product_token(), format!("rustOmium/{VERSION}"));
    }
}
