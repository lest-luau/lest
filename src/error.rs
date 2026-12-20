use std::fmt;

/// Classification of a [`ToolError`] so callers can react programmatically
/// (for example, invalidating a stale place-version pin on HTTP 404).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ErrorKind {
    General,
    HttpStatus { status: u16 },
    Timeout,
    Cancelled,
    Io,
}

/// A failure of lest itself, as opposed to failing tests. Tool errors exit
/// with code 2; test failures exit with code 1. The two are never conflated.
#[derive(Debug)]
pub struct ToolError {
    pub kind: ErrorKind,
    pub message: String,
}

impl ToolError {
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            kind: ErrorKind::General,
            message: message.into(),
        }
    }

    pub fn with_kind(kind: ErrorKind, message: impl Into<String>) -> Self {
        Self {
            kind,
            message: message.into(),
        }
    }

    pub fn http_status(status: u16, message: impl Into<String>) -> Self {
        Self::with_kind(ErrorKind::HttpStatus { status }, message)
    }

    pub fn is_http_status(&self, status: u16) -> bool {
        self.kind == ErrorKind::HttpStatus { status }
    }
}

impl From<String> for ToolError {
    fn from(message: String) -> Self {
        Self::new(message)
    }
}

impl fmt::Display for ToolError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for ToolError {}
