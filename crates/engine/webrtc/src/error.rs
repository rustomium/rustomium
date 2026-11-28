//! Errors, named as the `DOMException`s (or `TypeError`) the API throws.

/// Which exception a failure becomes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ErrorKind {
    /// `InvalidStateError`.
    InvalidState,
    /// `InvalidAccessError`.
    InvalidAccess,
    /// `OperationError`.
    Operation,
    /// `InvalidModificationError`.
    InvalidModification,
    /// `SyntaxError`.
    Syntax,
    /// `NotSupportedError`.
    NotSupported,
    /// `TypeError`.
    Type,
}

impl ErrorKind {
    /// The exception's name.
    pub fn name(self) -> &'static str {
        match self {
            ErrorKind::InvalidState => "InvalidStateError",
            ErrorKind::InvalidAccess => "InvalidAccessError",
            ErrorKind::Operation => "OperationError",
            ErrorKind::InvalidModification => "InvalidModificationError",
            ErrorKind::Syntax => "SyntaxError",
            ErrorKind::NotSupported => "NotSupportedError",
            ErrorKind::Type => "TypeError",
        }
    }
}

/// A failed operation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Error {
    /// The exception.
    pub kind: ErrorKind,
    /// Its message (the part after Chrome's "Failed to execute …" prefix).
    pub message: String,
}

impl Error {
    /// A new error.
    pub fn new(kind: ErrorKind, message: impl Into<String>) -> Error {
        Error {
            kind,
            message: message.into(),
        }
    }
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.kind.name(), self.message)
    }
}

impl std::error::Error for Error {}
