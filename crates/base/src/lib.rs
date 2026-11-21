//! Common types, logging, tracing and task scheduling shared by all browser crates.

#![forbid(unsafe_code)]

/// Product name shown in the UI and in the user-agent string.
pub const PRODUCT_NAME: &str = "rustOmium";

/// Version of the browser, taken from the workspace version.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

/// Returns `"<product>/<version>"`, the product token used in the user-agent string.
pub fn product_token() -> String {
    format!("{PRODUCT_NAME}/{VERSION}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn product_token_contains_name_and_version() {
        assert_eq!(product_token(), format!("rustOmium/{VERSION}"));
    }
}
