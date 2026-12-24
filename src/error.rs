//! The crate-wide error type.

/// Everything that can go wrong inside cepheid.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// An operating-system level failure.
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
    /// Stored or received bytes failed validation.
    #[error("corrupt data: {0}")]
    Corrupt(String),
    /// A configured limit would have been exceeded.
    #[error("limit exceeded: {0}")]
    Limit(String),
    /// The caller supplied something that is not acceptable.
    #[error("invalid input: {0}")]
    Invalid(String),
    /// A query could not be parsed or evaluated.
    #[error("query error: {0}")]
    Query(String),
}

/// Shorthand used throughout the crate.
pub type Result<T> = std::result::Result<T, Error>;

impl Error {
    pub(crate) fn corrupt(msg: impl Into<String>) -> Self {
        Self::Corrupt(msg.into())
    }
    pub(crate) fn invalid(msg: impl Into<String>) -> Self {
        Self::Invalid(msg.into())
    }
    pub(crate) fn limit(msg: impl Into<String>) -> Self {
        Self::Limit(msg.into())
    }
    pub(crate) fn query(msg: impl Into<String>) -> Self {
        Self::Query(msg.into())
    }
}
