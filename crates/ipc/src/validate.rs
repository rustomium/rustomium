//! Semantic validation of messages from less-privileged processes (SEC-004).
//!
//! Decoding only proves a message is well-formed. Before a privileged process
//! acts on a message from a renderer (or any sandboxed process), it must also
//! check that the message is *allowed*: ids in range, origins matching the
//! sender's site, sizes sane. Treat every renderer as compromised.

use std::fmt;

/// Implemented by messages that a privileged process receives.
pub trait Validate {
    /// Returns an error if the message must be rejected. A rejected message
    /// should lead to the sending process being terminated.
    fn validate(&self) -> Result<(), ValidationError>;
}

/// Why a message was rejected.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ValidationError {
    reason: String,
}

impl ValidationError {
    /// Creates an error with a human-readable reason (logged, never shown to web content).
    pub fn new(reason: impl Into<String>) -> Self {
        Self {
            reason: reason.into(),
        }
    }

    /// The reason the message was rejected.
    pub fn reason(&self) -> &str {
        &self.reason
    }
}

impl fmt::Display for ValidationError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "invalid message: {}", self.reason)
    }
}

impl std::error::Error for ValidationError {}
