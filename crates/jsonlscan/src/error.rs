//! Errors.

use std::fmt;

/// A query that can't run: a malformed spec, path or option.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{message}")]
pub struct SpecError {
    message: String,
}

impl SpecError {
    /// An error with this message.
    #[must_use]
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
        }
    }

    /// The message.
    #[must_use]
    pub fn message(&self) -> &str {
        &self.message
    }
}

/// Why a whole scan failed. Problems with single files or lines don't fail a scan: they are
/// counted in [`crate::Stats`].
#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// The query or options are invalid.
    #[error(transparent)]
    Spec(#[from] SpecError),
    /// The thread pool couldn't be built.
    #[error("could not start the thread pool: {0}")]
    ThreadPool(#[from] rayon::ThreadPoolBuildError),
    /// The query was cancelled via [`crate::Options::cancel`].
    #[error("query cancelled")]
    Cancelled,
}

/// A file that couldn't be read (completely or at all).
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct FileError {
    /// The path as it was listed.
    pub path: String,
    /// What went wrong.
    pub message: String,
}

impl fmt::Display for FileError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.path, self.message)
    }
}
