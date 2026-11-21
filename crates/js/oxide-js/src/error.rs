//! [`JsError`]: errors crossing the Rust/JavaScript boundary.

use std::fmt;

/// Identifies the original JavaScript value behind a [`JsError::Thrown`]
/// produced by the engine. When such an error is returned from a native
/// function, the original value is re-thrown (identity preserved) as long
/// as the runtime still remembers it (the most recent few exceptions).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ExceptionId(pub(crate) u64);

/// An error produced while evaluating JavaScript, or returned by Rust code
/// to be thrown into JavaScript.
///
/// `JsError` is plain data (`Send + Sync`), so it works with `?`,
/// `Box<dyn Error + Send + Sync>` and error-handling crates. To get the
/// thrown JavaScript value itself, use
/// [`Runtime::exception_value`](crate::Runtime::exception_value).
///
/// ```
/// use oxide_js::{JsError, Runtime};
///
/// let mut rt = Runtime::new();
/// let err = rt.eval("null.x").unwrap_err();
/// assert_eq!(err.name(), "TypeError");
///
/// // Errors created in Rust become JS exceptions of the same name.
/// rt.register_function("fail", |_cx| -> Result<(), JsError> {
///     Err(JsError::range_error("out of range"))
/// })
/// .unwrap();
/// let msg: String = rt
///     .eval("try { fail() } catch (e) { e instanceof RangeError ? e.message : 'no' }")
///     .unwrap()
///     .try_into()
///     .unwrap();
/// assert_eq!(msg, "out of range");
/// ```
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum JsError {
    /// Early (parse-time) `SyntaxError`.
    Syntax(String),
    /// An exception. `name` is the thrown value's constructor name
    /// (e.g. `"TypeError"`, `"Test262Error"`).
    Thrown {
        /// Constructor name of the thrown value (empty for primitives).
        name: String,
        /// The value's `message`, or its string conversion.
        message: String,
        /// Stack frame lines (`"\n    at …"` each; empty when unknown).
        stack: String,
        /// The original thrown value, when the error came from the engine.
        exception: Option<ExceptionId>,
    },
    /// Execution was stopped (step budget, heap limit or interrupt). Not
    /// catchable by scripts.
    Halted(String),
    /// The engine does not implement what was needed to run this code yet.
    Unimplemented(&'static str),
}

impl JsError {
    /// An exception with the given constructor `name` (`"TypeError"`, …)
    /// and message. Thrown into JavaScript as an instance of the standard
    /// error constructor of that name, or as an `Error` whose `name`
    /// property is `name`.
    pub fn new(name: impl Into<String>, message: impl Into<String>) -> JsError {
        JsError::Thrown {
            name: name.into(),
            message: message.into(),
            stack: String::new(),
            exception: None,
        }
    }

    /// An `Error`.
    pub fn error(message: impl Into<String>) -> JsError {
        JsError::new("Error", message)
    }

    /// A `TypeError`.
    pub fn type_error(message: impl Into<String>) -> JsError {
        JsError::new("TypeError", message)
    }

    /// A `RangeError`.
    pub fn range_error(message: impl Into<String>) -> JsError {
        JsError::new("RangeError", message)
    }

    /// A `ReferenceError`.
    pub fn reference_error(message: impl Into<String>) -> JsError {
        JsError::new("ReferenceError", message)
    }

    /// The error's name: the constructor name of a thrown value,
    /// `"SyntaxError"` for early errors, `"Halted"` / `"Unimplemented"`
    /// otherwise.
    pub fn name(&self) -> &str {
        match self {
            JsError::Syntax(_) => "SyntaxError",
            JsError::Thrown { name, .. } => name,
            JsError::Halted(_) => "Halted",
            JsError::Unimplemented(_) => "Unimplemented",
        }
    }

    /// The error message.
    pub fn message(&self) -> &str {
        match self {
            JsError::Syntax(m) | JsError::Halted(m) => m,
            JsError::Thrown { message, .. } => message,
            JsError::Unimplemented(m) => m,
        }
    }

    /// The JavaScript stack frames (`"\n    at …"` lines), if known.
    pub fn stack(&self) -> &str {
        match self {
            JsError::Thrown { stack, .. } => stack,
            _ => "",
        }
    }

    /// Whether execution was halted (limit or interrupt) rather than an
    /// exception thrown.
    pub fn is_halted(&self) -> bool {
        matches!(self, JsError::Halted(_))
    }

    /// The id of the original thrown value, if this error came from the
    /// engine.
    pub fn exception_id(&self) -> Option<ExceptionId> {
        match self {
            JsError::Thrown { exception, .. } => *exception,
            _ => None,
        }
    }
}

impl fmt::Display for JsError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            JsError::Syntax(msg) => write!(f, "SyntaxError: {msg}"),
            JsError::Thrown {
                name,
                message,
                stack,
                ..
            } => write!(f, "uncaught {name}: {message}{stack}"),
            JsError::Halted(why) => write!(f, "halted: {why}"),
            JsError::Unimplemented(what) => write!(f, "not implemented yet: {what}"),
        }
    }
}

impl std::error::Error for JsError {}

impl From<&str> for JsError {
    /// An `Error` with this message.
    fn from(message: &str) -> JsError {
        JsError::error(message)
    }
}

impl From<String> for JsError {
    /// An `Error` with this message.
    fn from(message: String) -> JsError {
        JsError::error(message)
    }
}
