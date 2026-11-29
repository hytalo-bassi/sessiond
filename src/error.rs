//! Structured errors for the in-process configuration engine.
//!
//! Error codes mirror the stable public codes in the architecture so a future
//! D-Bus adapter can map them without inspecting messages. Messages are for
//! diagnostics and must not be treated as stable protocol data.

use std::fmt;

/// Stable category used to map an internal failure to a public error code.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ErrorCode {
    InvalidConfig,
    SchemaValidationFailed,
    UnknownKey,
    ReadOnlyKey,
    InvalidValue,
    RevisionConflict,
    NamespaceConflict,
    UnsupportedProtocol,
    PersistenceFailed,
    ReloadFailed,
    RateLimited,
}

impl ErrorCode {
    /// Returns the public code name without the D-Bus interface prefix.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::InvalidConfig => "INVALID_CONFIG",
            Self::SchemaValidationFailed => "SCHEMA_VALIDATION_FAILED",
            Self::UnknownKey => "UNKNOWN_KEY",
            Self::ReadOnlyKey => "READ_ONLY_KEY",
            Self::InvalidValue => "INVALID_VALUE",
            Self::RevisionConflict => "REVISION_CONFLICT",
            Self::NamespaceConflict => "NAMESPACE_CONFLICT",
            Self::UnsupportedProtocol => "UNSUPPORTED_PROTOCOL",
            Self::PersistenceFailed => "PERSISTENCE_FAILED",
            Self::ReloadFailed => "RELOAD_FAILED",
            Self::RateLimited => "RATE_LIMITED",
        }
    }
}

/// A structured configuration-engine error.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConfigError {
    pub code: ErrorCode,
    pub message: String,
}

impl ConfigError {
    /// Creates an error with an explicit stable code.
    pub fn new(code: ErrorCode, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }

    /// Creates an `INVALID_CONFIG` error.
    pub fn invalid_config(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::InvalidConfig, message)
    }

    /// Creates a `SCHEMA_VALIDATION_FAILED` error.
    pub fn schema(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::SchemaValidationFailed, message)
    }

    /// Creates an `UNKNOWN_KEY` error.
    pub fn unknown_key(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::UnknownKey, message)
    }

    /// Creates a `READ_ONLY_KEY` error.
    pub fn read_only(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::ReadOnlyKey, message)
    }

    /// Creates an `INVALID_VALUE` error.
    pub fn invalid_value(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::InvalidValue, message)
    }

    /// Creates a `REVISION_CONFLICT` error.
    pub fn revision_conflict(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::RevisionConflict, message)
    }

    /// Creates a `NAMESPACE_CONFLICT` error.
    pub fn namespace_conflict(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::NamespaceConflict, message)
    }

    /// Creates an `UNSUPPORTED_PROTOCOL` error.
    pub fn unsupported(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::UnsupportedProtocol, message)
    }

    /// Creates a `PERSISTENCE_FAILED` error.
    pub fn persistence(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::PersistenceFailed, message)
    }

    /// Creates a `RELOAD_FAILED` error.
    pub fn reload(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::ReloadFailed, message)
    }

    /// Creates a `RATE_LIMITED` error.
    pub fn rate_limited(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::RateLimited, message)
    }
}

impl fmt::Display for ConfigError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.code.as_str(), self.message)
    }
}

impl std::error::Error for ConfigError {}

/// Result type used throughout the configuration engine.
pub type Result<T> = std::result::Result<T, ConfigError>;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stable_codes_and_constructors_are_complete() {
        let codes = [
            ErrorCode::InvalidConfig,
            ErrorCode::SchemaValidationFailed,
            ErrorCode::UnknownKey,
            ErrorCode::ReadOnlyKey,
            ErrorCode::InvalidValue,
            ErrorCode::RevisionConflict,
            ErrorCode::NamespaceConflict,
            ErrorCode::UnsupportedProtocol,
            ErrorCode::PersistenceFailed,
            ErrorCode::ReloadFailed,
            ErrorCode::RateLimited,
        ];
        let expected = [
            "INVALID_CONFIG",
            "SCHEMA_VALIDATION_FAILED",
            "UNKNOWN_KEY",
            "READ_ONLY_KEY",
            "INVALID_VALUE",
            "REVISION_CONFLICT",
            "NAMESPACE_CONFLICT",
            "UNSUPPORTED_PROTOCOL",
            "PERSISTENCE_FAILED",
            "RELOAD_FAILED",
            "RATE_LIMITED",
        ];
        for (code, name) in codes.iter().zip(expected) {
            assert_eq!(code.as_str(), name);
        }

        let error = ConfigError::new(ErrorCode::InvalidValue, "bad");
        assert_eq!(error.to_string(), "INVALID_VALUE: bad");
        assert_eq!(
            ConfigError::invalid_config("x").code,
            ErrorCode::InvalidConfig
        );
        assert_eq!(
            ConfigError::schema("x").code,
            ErrorCode::SchemaValidationFailed
        );
        assert_eq!(ConfigError::unknown_key("x").code, ErrorCode::UnknownKey);
        assert_eq!(ConfigError::read_only("x").code, ErrorCode::ReadOnlyKey);
        assert_eq!(
            ConfigError::invalid_value("x").code,
            ErrorCode::InvalidValue
        );
        assert_eq!(
            ConfigError::revision_conflict("x").code,
            ErrorCode::RevisionConflict
        );
        assert_eq!(
            ConfigError::namespace_conflict("x").code,
            ErrorCode::NamespaceConflict
        );
        assert_eq!(
            ConfigError::unsupported("x").code,
            ErrorCode::UnsupportedProtocol
        );
        assert_eq!(
            ConfigError::persistence("x").code,
            ErrorCode::PersistenceFailed
        );
        assert_eq!(ConfigError::reload("x").code, ErrorCode::ReloadFailed);
        assert_eq!(ConfigError::rate_limited("x").code, ErrorCode::RateLimited);
    }
}
