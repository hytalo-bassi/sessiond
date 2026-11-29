//! Namespace and dotted-path parsing.
//!
//! Paths and namespaces use only characters that are safe as D-Bus name
//! elements, so a future adapter can build match rules that filter by `arg0`.

use crate::error::{ConfigError, Result};
use crate::limits::MAX_PATH_BYTES;

/// A validated dotted configuration path.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ConfigPath {
    segments: Vec<String>,
}

impl ConfigPath {
    /// Parses a dotted path and rejects invalid segments or oversized input.
    pub fn parse(input: &str) -> Result<Self> {
        if input.is_empty() || input.len() > MAX_PATH_BYTES {
            return Err(ConfigError::invalid_value(format!(
                "path must be 1..{MAX_PATH_BYTES} bytes"
            )));
        }
        let segments = input
            .split('.')
            .map(|segment| segment.to_string())
            .collect::<Vec<_>>();
        if !segments.iter().all(|segment| is_valid_segment(segment)) {
            return Err(ConfigError::invalid_value(format!(
                "invalid path segment in {input:?}"
            )));
        }
        Ok(Self { segments })
    }

    /// Returns the namespace that owns this path.
    pub fn namespace(&self) -> Result<Namespace> {
        Namespace::from_path(self)
    }

    /// Returns the path relative to its namespace.
    pub fn relative_key(&self) -> Result<String> {
        let namespace = self.namespace()?;
        let skip = if namespace.is_meta() { 1 } else { 2 };
        if self.segments.len() <= skip {
            return Err(ConfigError::invalid_value(
                "path does not contain a key".to_string(),
            ));
        }
        Ok(self.segments[skip..].join("."))
    }

    /// Returns the dotted path as a string.
    pub fn as_str(&self) -> String {
        self.segments.join(".")
    }

    /// Returns the parsed segments.
    pub fn segments(&self) -> &[String] {
        &self.segments
    }

    /// Returns true when this path is inside the given namespace.
    pub fn is_in_namespace(&self, namespace: &Namespace) -> bool {
        match self.namespace() {
            Ok(actual) => actual == *namespace,
            Err(_) => false,
        }
    }
}

/// A validated namespace identifier.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Namespace(String);

impl Namespace {
    /// Parses a namespace identifier.
    pub fn parse(input: &str) -> Result<Self> {
        let candidate = Self(input.to_string());
        if candidate.is_valid() {
            Ok(candidate)
        } else {
            Err(ConfigError::invalid_value(format!(
                "invalid namespace {input:?}"
            )))
        }
    }

    /// Derives the namespace from a validated path.
    pub fn from_path(path: &ConfigPath) -> Result<Self> {
        let segments = path.segments();
        let first = segments
            .first()
            .ok_or_else(|| ConfigError::invalid_value("path has no namespace".to_string()))?;
        if first == "meta" {
            return Self::parse("meta");
        }
        if segments.len() < 2 {
            return Err(ConfigError::invalid_value(
                "namespace requires two segments".to_string(),
            ));
        }
        Self::parse(&format!("{}.{}", first, segments[1]))
    }

    /// Returns the extension namespace derived from a program ID.
    pub fn for_program(program_id: &str) -> Result<Self> {
        let ext_id = program_id.replace('.', "_");
        Self::parse(&format!("extensions.{ext_id}"))
    }

    /// Returns the namespace as a string.
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// Returns true for the read-only `meta` namespace.
    pub fn is_meta(&self) -> bool {
        self.0 == "meta"
    }

    /// Returns true for an `extensions.*` namespace.
    pub fn is_extension(&self) -> bool {
        self.0.starts_with("extensions.")
    }

    fn is_valid(&self) -> bool {
        let segments = self.0.split('.').collect::<Vec<_>>();
        if self.0.is_empty() || self.0.len() > MAX_PATH_BYTES {
            return false;
        }
        if !segments.iter().all(|segment| is_valid_segment(segment)) {
            return false;
        }
        match segments.first() {
            Some(&"meta") => segments.len() == 1,
            Some(&"config") | Some(&"extensions") => segments.len() == 2,
            _ => false,
        }
    }
}

/// Returns true when a segment matches the architecture's `[a-z][a-z0-9_]*` rule.
pub fn is_valid_segment(segment: &str) -> bool {
    let bytes = segment.as_bytes();
    if bytes.is_empty() {
        return false;
    }
    if !bytes[0].is_ascii_lowercase() {
        return false;
    }
    bytes[1..]
        .iter()
        .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || *byte == b'_')
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths_validate_segments_and_namespaces() {
        let path = ConfigPath::parse("config.panel.height").expect("valid path");
        assert_eq!(path.namespace().unwrap().as_str(), "config.panel");
        assert_eq!(path.relative_key().unwrap(), "height");

        let meta = ConfigPath::parse("meta.protocol_version").expect("valid path");
        assert!(meta.namespace().unwrap().is_meta());
        assert_eq!(meta.relative_key().unwrap(), "protocol_version");

        assert!(ConfigPath::parse("Config.Panel.height").is_err());
        assert!(ConfigPath::parse("config.panel.height-1").is_err());
        assert!(ConfigPath::parse("extensions.my_ext.value").is_ok());
        assert_eq!(
            Namespace::for_program("org.theos.panel").unwrap().as_str(),
            "extensions.org_theos_panel"
        );
    }

    #[test]
    fn parsing_rejects_empty_oversized_and_malformed_names() {
        assert!(ConfigPath::parse("").is_err());
        assert!(ConfigPath::parse(&"a".repeat(MAX_PATH_BYTES + 1)).is_err());
        assert!(ConfigPath::parse("config..height").is_err());
        assert!(ConfigPath::parse("config.panel.Height").is_err());
        assert!(Namespace::parse("").is_err());
        assert!(Namespace::parse(&"a".repeat(MAX_PATH_BYTES + 1)).is_err());
        assert!(Namespace::parse("config").is_err());
        assert!(Namespace::parse("config.panel.extra").is_err());
        assert!(Namespace::parse("meta.extra").is_err());
        assert!(Namespace::parse("unknown.ns").is_err());
        assert!(!is_valid_segment(""));
        assert!(!is_valid_segment("Panel"));
        assert!(is_valid_segment("panel_1"));
    }

    #[test]
    fn namespace_derivation_and_membership_handle_boundaries() {
        let meta = ConfigPath::parse("meta.protocol_version").unwrap();
        assert_eq!(Namespace::from_path(&meta).unwrap().as_str(), "meta");
        assert!(ConfigPath::parse("config").unwrap().namespace().is_err());
        assert!(meta.relative_key().is_ok());
        assert!(ConfigPath::parse("meta").unwrap().relative_key().is_err());
        assert!(
            ConfigPath::parse("config.panel")
                .unwrap()
                .relative_key()
                .is_err()
        );

        let panel = Namespace::parse("config.panel").unwrap();
        let height = ConfigPath::parse("config.panel.height").unwrap();
        assert!(height.is_in_namespace(&panel));
        assert!(!height.is_in_namespace(&Namespace::parse("config.osd").unwrap()));
        assert!(!panel.is_meta());
        assert!(!panel.is_extension());
        assert!(
            Namespace::parse("extensions.org_theos_panel")
                .unwrap()
                .is_extension()
        );
    }
}
