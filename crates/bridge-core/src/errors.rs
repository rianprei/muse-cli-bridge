//! Typed bridge errors carrying the HTTP status adapters should map to.
//!
//! Port of `src/muse_cli_bridge/errors.py`. Error *messages* may quote
//! upstream text, so CLI/HTTP surfaces must render only the fixed,
//! status-keyed message from [`BridgeError::safe_message`] (or a validated
//! fixed `code`), never the message itself.

use std::fmt;

/// Which Python exception class this error corresponds to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ErrorKind {
    /// `BridgeError` (default status 500).
    Bridge,
    /// `MissingAuth` (default status 401).
    MissingAuth,
    /// `EngineUnavailable` (default status 503).
    EngineUnavailable,
}

impl ErrorKind {
    pub fn default_status(self) -> u16 {
        match self {
            ErrorKind::Bridge => 500,
            ErrorKind::MissingAuth => 401,
            ErrorKind::EngineUnavailable => 503,
        }
    }
}

/// Base bridge error: a message plus the HTTP status adapters map to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BridgeError {
    kind: ErrorKind,
    message: String,
    status_code: u16,
    code: Option<String>,
}

impl BridgeError {
    pub fn new(message: impl Into<String>) -> Self {
        Self::with_kind(ErrorKind::Bridge, message)
    }

    pub fn with_kind(kind: ErrorKind, message: impl Into<String>) -> Self {
        BridgeError {
            kind,
            message: message.into(),
            status_code: kind.default_status(),
            code: None,
        }
    }

    /// `MissingAuth(message)` — no usable credential for the engine.
    pub fn missing_auth(message: impl Into<String>) -> Self {
        Self::with_kind(ErrorKind::MissingAuth, message)
    }

    /// `EngineUnavailable(message)` — engine cannot serve right now.
    pub fn engine_unavailable(message: impl Into<String>) -> Self {
        Self::with_kind(ErrorKind::EngineUnavailable, message)
    }

    /// Override the status code, mirroring Python's `status_code=` kwarg.
    pub fn with_status(mut self, status_code: u16) -> Self {
        self.status_code = status_code;
        self
    }

    /// Attach a fixed, content-free error code (e.g. `invalid_approval_mode`).
    ///
    /// Codes are the only error text allowed to reach a user surface, and only
    /// after [`BridgeError::safe_code`] validates their shape.
    pub fn with_code(mut self, code: impl Into<String>) -> Self {
        self.code = Some(code.into());
        self
    }

    pub fn kind(&self) -> ErrorKind {
        self.kind
    }

    pub fn message(&self) -> &str {
        &self.message
    }

    pub fn status_code(&self) -> u16 {
        self.status_code
    }

    pub fn code(&self) -> Option<&str> {
        self.code.as_deref()
    }

    /// Fixed, status-keyed, secret-free message (Python `_safe_message`).
    pub fn safe_message(&self) -> &'static str {
        match self.status_code {
            400 => "invalid bind address",
            401 => "authentication required",
            502 => "all engines failed",
            503 => "engine unavailable",
            _ => "internal error",
        }
    }

    /// The fixed code if it has the safe shape, else `"internal error"`
    /// (Python `_safe_code`): 1..=64 chars of `[a-z0-9_]`.
    pub fn safe_code(&self) -> &str {
        match self.code.as_deref() {
            Some(code) if is_safe_code(code) => code,
            _ => "internal error",
        }
    }
}

/// True when `code` is a fixed token safe to show (never free text).
pub fn is_safe_code(code: &str) -> bool {
    !code.is_empty()
        && code.len() <= 64
        && code
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
}

impl fmt::Display for BridgeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // Internal display only; user surfaces use safe_message()/safe_code().
        write!(f, "{}", self.message)
    }
}

impl std::error::Error for BridgeError {}

impl From<std::io::Error> for BridgeError {
    fn from(_: std::io::Error) -> Self {
        // Never carry io error text: it can quote paths or upstream detail.
        BridgeError::new("internal error")
    }
}

pub type Result<T> = std::result::Result<T, BridgeError>;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_statuses_match_python() {
        assert_eq!(BridgeError::new("x").status_code(), 500);
        assert_eq!(BridgeError::missing_auth("x").status_code(), 401);
        assert_eq!(BridgeError::engine_unavailable("x").status_code(), 503);
        assert_eq!(
            BridgeError::missing_auth("x")
                .with_status(503)
                .status_code(),
            503
        );
    }

    #[test]
    fn safe_message_is_status_keyed_and_never_echoes() {
        let secret = "hatch_sess=do-not-print";
        for (status, expected) in [
            (400, "invalid bind address"),
            (401, "authentication required"),
            (502, "all engines failed"),
            (503, "engine unavailable"),
            (500, "internal error"),
        ] {
            let err = BridgeError::new(secret).with_status(status);
            assert_eq!(err.safe_message(), expected);
            assert!(!err.safe_message().contains("do-not-print"));
        }
    }

    #[test]
    fn safe_code_validates_shape() {
        assert_eq!(
            BridgeError::new("x")
                .with_code("invalid_approval_mode")
                .safe_code(),
            "invalid_approval_mode"
        );
        for bad in ["", "Has Upper", "with-dash", "token=abc"] {
            assert_eq!(
                BridgeError::new("x").with_code(bad).safe_code(),
                "internal error"
            );
        }
        assert_eq!(BridgeError::new("x").safe_code(), "internal error");
    }
}
