//! Network service configuration.

use rustomium_ipc::{Validate, ValidationError};
use serde::{Deserialize, Serialize};

/// Settings for a network service instance.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NetConfig {
    /// The `User-Agent` header (see [`default_user_agent`]).
    pub user_agent: String,
    /// The `Accept-Language` header.
    pub accept_language: String,
    /// Time allowed to establish a TCP connection.
    pub connect_timeout_ms: u64,
    /// Default time allowed until a response head arrives (per request, including redirects).
    pub request_timeout_ms: u64,
    /// Longest pause allowed between two body chunks.
    pub body_idle_timeout_ms: u64,
    /// Largest decoded response body; larger bodies fail with `BodyTooLarge`.
    pub max_body_size: u64,
    /// Whether `file:` URLs may be loaded (navigations only).
    pub allow_file_urls: bool,
    /// Verify server certificates with the OS trust store (`rustls-platform-verifier`).
    /// When false, only [`NetConfig::extra_root_certificates`] are trusted.
    pub use_platform_verifier: bool,
    /// Additional trusted root certificates (DER). **For tests only**: the
    /// browser never sets this. Combined with the OS store if
    /// `use_platform_verifier` is true.
    pub extra_root_certificates: Vec<Vec<u8>>,
    /// Forward fetches of URLs with custom schemes ([`crate::is_custom_scheme`],
    /// e.g. `app://`) to the control connection's scheme handler
    /// ([`crate::NetClient::set_scheme_handler`]) instead of failing them.
    #[serde(default)]
    pub scheme_handlers: bool,
}

/// Platform part of the user-agent string, as other browsers report it.
fn platform() -> &'static str {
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

/// `Mozilla/5.0 (<platform>) rustOmium/<version>`, built from
/// [`rustomium_base::product_token`].
pub fn default_user_agent() -> String {
    format!(
        "Mozilla/5.0 ({}) {}",
        platform(),
        rustomium_base::product_token()
    )
}

impl Default for NetConfig {
    fn default() -> NetConfig {
        NetConfig {
            user_agent: default_user_agent(),
            accept_language: "en-US,en;q=0.9".into(),
            connect_timeout_ms: 30_000,
            request_timeout_ms: 60_000,
            body_idle_timeout_ms: 60_000,
            max_body_size: 512 * 1024 * 1024,
            allow_file_urls: true,
            use_platform_verifier: true,
            extra_root_certificates: Vec::new(),
            scheme_handlers: false,
        }
    }
}

impl Validate for NetConfig {
    fn validate(&self) -> Result<(), ValidationError> {
        let header_ok =
            |s: &str| s.len() <= 1024 && crate::headers::is_valid_header_value(s.as_bytes());
        if !header_ok(&self.user_agent) || !header_ok(&self.accept_language) {
            return Err(ValidationError::new(
                "invalid User-Agent or Accept-Language",
            ));
        }
        if self.connect_timeout_ms == 0
            || self.request_timeout_ms == 0
            || self.body_idle_timeout_ms == 0
        {
            return Err(ValidationError::new("timeouts must be positive"));
        }
        if self.extra_root_certificates.len() > 64
            || self
                .extra_root_certificates
                .iter()
                .any(|c| c.len() > 64 * 1024)
        {
            return Err(ValidationError::new(
                "too many or too large root certificates",
            ));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn user_agent_has_product_token() {
        let ua = default_user_agent();
        assert!(ua.starts_with("Mozilla/5.0 ("));
        assert!(ua.ends_with(&rustomium_base::product_token()));
        assert!(NetConfig::default().validate().is_ok());
        let bad = NetConfig {
            user_agent: "x\r\ny".into(),
            ..NetConfig::default()
        };
        assert!(bad.validate().is_err());
    }
}
