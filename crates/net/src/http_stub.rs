//! Stand-in for the HTTP client stack when the `http` feature is off:
//! HTTP(S) URLs fail with [`NetError::UnsupportedScheme`].

use crate::config::NetConfig;
use crate::error::NetError;

/// No HTTP client in this build.
#[derive(Debug)]
pub(crate) struct HttpClient;

/// Always fails: this build has no HTTP support.
pub(crate) fn build_client(_config: &NetConfig) -> Result<HttpClient, NetError> {
    Err(NetError::UnsupportedScheme(
        "http (built without the `http` feature)".into(),
    ))
}

/// Always fails: this build has no HTTP support.
pub(crate) fn build_ws_client(config: &NetConfig) -> Result<HttpClient, NetError> {
    build_client(config)
}
