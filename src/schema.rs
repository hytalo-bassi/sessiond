//! Schema model and value validation.
//!
//! Schemas are represented as plain Rust data so the engine can be tested
//! independently of files. `serialization` constructs these types after
//! validating the JSON file format and its size limit.

use std::collections::{BTreeMap, BTreeSet};

use regex::Regex;

use crate::error::{ConfigError, Result};
use crate::limits::{MAX_CUSTOM_VALUE_BYTES, MAX_CUSTOM_VALUE_DEPTH};
use crate::path::{ConfigPath, Namespace, is_valid_segment};
use crate::registry::ProgramId;
use crate::value::Value;

/// Schema-declared value kind.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ValueKind {
    Bool,
    Int,
    Float,
    String,
    Enum,
    Array,
    Object,
}

impl ValueKind {
    /// Returns the schema type name.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Bool => "bool",
            Self::Int => "int",
            Self::Float => "float",
            Self::String => "string",
            Self::Enum => "enum",
            Self::Array => "array",
            Self::Object => "object",
        }
    }
}

/// Constraints for one schema key.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Constraints {
    pub min_int: Option<i64>,
    pub max_int: Option<i64>,
    pub min_float: Option<f64>,
    pub max_float: Option<f64>,
    pub min_length: Option<usize>,
    pub max_length: Option<usize>,
    pub pattern: Option<String>,
    pub values: Option<Vec<String>>,
    pub items: Option<ValueKind>,
    pub max_items: Option<usize>,
}

/// Definition of one declared key.
#[derive(Clone, Debug, PartialEq)]
pub struct KeyDefinition {
    pub kind: ValueKind,
    pub default: Value,
    pub writable: bool,
    pub description: Option<String>,
    pub constraints: Constraints,
    pub children: BTreeMap<String, KeyDefinition>,
}

impl KeyDefinition {
    /// Creates a writable scalar definition.
    pub fn new(kind: ValueKind, default: Value) -> Self {
        Self {
            kind,
            default,
            writable: true,
            description: None,
            constraints: Constraints::default(),
            children: BTreeMap::new(),
        }
    }

    /// Returns whether the definition is a leaf that can be written directly.
    pub fn is_leaf(&self) -> bool {
        self.children.is_empty()
    }
}

/// Validated schema for one namespace.
#[derive(Clone, Debug, PartialEq)]
pub struct Schema {
    pub schema_version: u64,
    pub namespace: Namespace,
    pub owner: ProgramId,
    pub custom: bool,
    pub keys: BTreeMap<String, KeyDefinition>,
    pub renames: BTreeMap<ConfigPath, ConfigPath>,
}

impl Schema {
    /// Validates the schema and compiles its string patterns once.
    pub fn validate(&self) -> Result<ValidatedSchema> {
        if self.schema_version == 0 {
            return Err(ConfigError::schema(
                "schema_version must be greater than zero".to_string(),
            ));
        }
        if self.namespace.is_meta() {
            return Err(ConfigError::schema(
                "meta cannot have a writable schema".to_string(),
            ));
        }
        if self.namespace.is_extension() {
            let expected = Namespace::for_program(self.owner.as_str())?;
            if expected != self.namespace {
                return Err(ConfigError::namespace_conflict(format!(
                    "extension namespace {} is not owned by {}",
                    self.namespace.as_str(),
                    self.owner.as_str()
                )));
            }
        }

        let mut patterns = BTreeMap::new();
        for (key, definition) in &self.keys {
            validate_key(key, definition, self.custom, key, &mut patterns)?;
        }
        for (old_path, new_path) in &self.renames {
            if old_path.namespace()? != self.namespace || new_path.namespace()? != self.namespace {
                return Err(ConfigError::schema(format!(
                    "rename {} -> {} leaves namespace {}",
                    old_path.as_str(),
                    new_path.as_str(),
                    self.namespace.as_str()
                )));
            }
        }

        let validated = ValidatedSchema {
            schema: self.clone(),
            patterns,
            defaults: BTreeMap::new(),
        };
        let mut defaults = BTreeMap::new();
        for path in validated.declared_paths() {
            let definition = validated
                .definition(&path)
                .ok_or_else(|| ConfigError::schema(format!("missing definition for {path:?}")))?;
            let normalized =
                validated.normalize_against_definition(&path, &definition.default, definition)?;
            defaults.insert(path, normalized);
        }
        Ok(ValidatedSchema {
            defaults,
            ..validated
        })
    }
}

/// A schema whose structural invariants and patterns have been checked.
#[derive(Clone, Debug)]
pub struct ValidatedSchema {
    pub schema: Schema,
    patterns: BTreeMap<String, Regex>,
    defaults: BTreeMap<String, Value>,
}

impl PartialEq for ValidatedSchema {
    fn eq(&self, other: &Self) -> bool {
        self.schema == other.schema && self.defaults == other.defaults
    }
}

impl Eq for ValidatedSchema {}

impl ValidatedSchema {
    /// Returns the schema namespace.
    pub fn namespace(&self) -> &Namespace {
        &self.schema.namespace
    }

    /// Returns the stable owner recorded in the schema.
    pub fn owner(&self) -> &ProgramId {
        &self.schema.owner
    }

    /// Returns true when undeclared keys are allowed.
    pub fn custom(&self) -> bool {
        self.schema.custom
    }

    /// Finds a declared definition by relative dotted key.
    pub fn definition(&self, relative: &str) -> Option<&KeyDefinition> {
        let mut segments = relative.split('.');
        let first = segments.next()?;
        let mut definition = self.schema.keys.get(first)?;
        for segment in segments {
            definition = definition.children.get(segment)?;
        }
        Some(definition)
    }

    /// Returns the normalized default for a declared relative path.
    pub fn normalized_default(&self, relative: &str) -> Option<&Value> {
        self.defaults.get(relative)
    }

    /// Returns all declared relative paths in deterministic order.
    pub fn declared_paths(&self) -> BTreeSet<String> {
        let mut paths = BTreeSet::new();
        for (key, definition) in &self.schema.keys {
            collect_paths(key, definition, &mut paths);
        }
        paths
    }

    /// Returns all relative paths that are writable leaves.
    pub fn writable_leaves(&self) -> BTreeSet<String> {
        self.declared_paths()
            .into_iter()
            .filter(|path| {
                self.definition(path)
                    .is_some_and(|definition| definition.is_leaf() && definition.writable)
            })
            .collect()
    }

    /// Validates a value and returns its normalized representation.
    ///
    /// An integer accepted for a float schema is normalized to `Float`; the
    /// reverse conversion is never performed.
    pub fn normalize_value(&self, relative: &str, value: &Value) -> Result<Value> {
        if let Some(definition) = self.definition(relative) {
            return self.normalize_against_definition(relative, value, definition);
        }
        if self.custom() {
            validate_custom_value(value)?;
            return Ok(value.clone());
        }
        Err(ConfigError::unknown_key(format!(
            "unknown key {relative:?} in namespace {}",
            self.namespace().as_str()
        )))
    }

    /// Validates a value found in an existing layer, ignoring `writable`.
    pub fn normalize_stored_value(&self, relative: &str, value: &Value) -> Result<Value> {
        self.normalize_value(relative, value)
    }

    fn normalize_against_definition(
        &self,
        relative: &str,
        value: &Value,
        definition: &KeyDefinition,
    ) -> Result<Value> {
        let constraints = &definition.constraints;
        match definition.kind {
            ValueKind::Bool => match value {
                Value::Bool(_) => Ok(value.clone()),
                _ => type_error(relative, "bool", value),
            },
            ValueKind::Int => match value {
                Value::Integer(number) => {
                    if constraints.min_int.is_some_and(|min| *number < min)
                        || constraints.max_int.is_some_and(|max| *number > max)
                    {
                        return Err(ConfigError::invalid_value(format!(
                            "integer {number} outside constraints for {relative:?}"
                        )));
                    }
                    Ok(value.clone())
                }
                _ => type_error(relative, "int", value),
            },
            ValueKind::Float => {
                let number = match value {
                    Value::Float(number) => *number,
                    Value::Integer(number) => *number as f64,
                    _ => return type_error(relative, "float", value),
                };
                if !number.is_finite() {
                    return Err(ConfigError::invalid_value(format!(
                        "float for {relative:?} must be finite"
                    )));
                }
                if constraints.min_float.is_some_and(|min| number < min)
                    || constraints.max_float.is_some_and(|max| number > max)
                {
                    return Err(ConfigError::invalid_value(format!(
                        "float {number} outside constraints for {relative:?}"
                    )));
                }
                Ok(Value::Float(number))
            }
            ValueKind::String => match value {
                Value::String(text) => {
                    validate_string(relative, text, constraints, self.patterns.get(relative))?;
                    Ok(value.clone())
                }
                _ => type_error(relative, "string", value),
            },
            ValueKind::Enum => match value {
                Value::String(text) => {
                    let values = constraints.values.as_ref().ok_or_else(|| {
                        ConfigError::schema(format!("enum {relative:?} has no values"))
                    })?;
                    if !values.iter().any(|candidate| candidate == text) {
                        return Err(ConfigError::invalid_value(format!(
                            "value {text:?} is not in enum {relative:?}"
                        )));
                    }
                    Ok(value.clone())
                }
                _ => type_error(relative, "enum", value),
            },
            ValueKind::Array => match value {
                Value::Array(items) => {
                    if constraints.max_items.is_some_and(|max| items.len() > max) {
                        return Err(ConfigError::invalid_value(format!(
                            "array {relative:?} exceeds max_items"
                        )));
                    }
                    let item_kind = constraints.items.ok_or_else(|| {
                        ConfigError::schema(format!("array {relative:?} has no item type"))
                    })?;
                    let mut normalized = Vec::with_capacity(items.len());
                    for (index, item) in items.iter().enumerate() {
                        let item_path = format!("{relative}[{index}]");
                        normalized.push(match item_kind {
                            ValueKind::Bool => match item {
                                Value::Bool(_) => item.clone(),
                                _ => type_error(&item_path, "bool", item)?,
                            },
                            ValueKind::Int => match item {
                                Value::Integer(_) => item.clone(),
                                _ => type_error(&item_path, "int", item)?,
                            },
                            ValueKind::Float => match item {
                                Value::Float(number) if number.is_finite() => item.clone(),
                                Value::Integer(number) => Value::Float(*number as f64),
                                _ => type_error(&item_path, "float", item)?,
                            },
                            ValueKind::String => match item {
                                Value::String(text) => {
                                    validate_string(
                                        &item_path,
                                        text,
                                        &Constraints::default(),
                                        None,
                                    )?;
                                    item.clone()
                                }
                                _ => type_error(&item_path, "string", item)?,
                            },
                            ValueKind::Enum | ValueKind::Array | ValueKind::Object => {
                                return Err(ConfigError::schema(format!(
                                    "unsupported array item type {:?}",
                                    item_kind
                                )));
                            }
                        });
                    }
                    Ok(Value::Array(normalized))
                }
                _ => type_error(relative, "array", value),
            },
            ValueKind::Object => match value {
                Value::Object(fields) => {
                    let mut normalized = BTreeMap::new();
                    for (key, child) in fields {
                        let child_path = format!("{relative}.{key}");
                        if let Some(child_definition) = definition.children.get(key) {
                            normalized.insert(
                                key.clone(),
                                self.normalize_against_definition(
                                    &child_path,
                                    child,
                                    child_definition,
                                )?,
                            );
                        } else if self.custom() {
                            validate_custom_value(child)?;
                            normalized.insert(key.clone(), child.clone());
                        } else {
                            return Err(ConfigError::unknown_key(format!(
                                "unknown nested key {child_path:?}"
                            )));
                        }
                    }
                    Ok(Value::Object(normalized))
                }
                _ => type_error(relative, "object", value),
            },
        }
    }
}

fn validate_key(
    key: &str,
    definition: &KeyDefinition,
    custom: bool,
    relative: &str,
    patterns: &mut BTreeMap<String, Regex>,
) -> Result<()> {
    if !is_valid_segment(key) {
        return Err(ConfigError::schema(format!("invalid key segment {key:?}")));
    }
    if definition.kind == ValueKind::Enum
        && (definition.constraints.values.is_none()
            || definition
                .constraints
                .values
                .as_ref()
                .is_some_and(Vec::is_empty))
    {
        return Err(ConfigError::schema(format!(
            "enum {relative:?} needs at least one value"
        )));
    }
    if definition.kind == ValueKind::Array && definition.constraints.items.is_none() {
        return Err(ConfigError::schema(format!(
            "array {relative:?} needs an item type"
        )));
    }

    let constraints = &definition.constraints;
    if constraints
        .min_int
        .is_some_and(|min| constraints.max_int.is_some_and(|max| min > max))
    {
        return Err(ConfigError::schema(format!(
            "invalid integer range for {relative:?}"
        )));
    }
    if constraints.min_float.is_some_and(|min| !min.is_finite())
        || constraints.max_float.is_some_and(|max| !max.is_finite())
        || constraints
            .min_float
            .zip(constraints.max_float)
            .is_some_and(|(min, max)| min > max)
    {
        return Err(ConfigError::schema(format!(
            "invalid float range for {relative:?}"
        )));
    }
    if constraints
        .min_length
        .zip(constraints.max_length)
        .is_some_and(|(min, max)| min > max)
    {
        return Err(ConfigError::schema(format!(
            "invalid string length range for {relative:?}"
        )));
    }
    if constraints
        .max_items
        .is_some_and(|max| max == 0 && definition.kind != ValueKind::Array)
    {
        return Err(ConfigError::schema(format!(
            "max_items is only valid for arrays at {relative:?}"
        )));
    }

    if let Some(pattern) = &constraints.pattern {
        if definition.kind != ValueKind::String {
            return Err(ConfigError::schema(format!(
                "pattern is only valid for strings at {relative:?}"
            )));
        }
        let compiled = Regex::new(pattern).map_err(|error| {
            ConfigError::schema(format!("invalid pattern for {relative:?}: {error}"))
        })?;
        patterns.insert(relative.to_string(), compiled);
    }

    let normalized_default = validate_default_shape(definition, relative, custom, patterns)?;
    if !defaults_equivalent(definition, &normalized_default, &definition.default) {
        return Err(ConfigError::schema(format!(
            "default for {relative:?} does not match its constraints"
        )));
    }

    for (child_key, child) in &definition.children {
        validate_key(
            child_key,
            child,
            custom,
            &format!("{relative}.{child_key}"),
            patterns,
        )?;
    }
    Ok(())
}

fn validate_default_shape(
    definition: &KeyDefinition,
    relative: &str,
    custom: bool,
    patterns: &BTreeMap<String, Regex>,
) -> Result<Value> {
    let constraints = &definition.constraints;
    match definition.kind {
        ValueKind::Bool => match definition.default {
            Value::Bool(_) => Ok(definition.default.clone()),
            _ => type_error(relative, "bool", &definition.default),
        },
        ValueKind::Int => match definition.default {
            Value::Integer(number) => {
                if constraints.min_int.is_some_and(|min| number < min)
                    || constraints.max_int.is_some_and(|max| number > max)
                {
                    return Err(ConfigError::schema(format!(
                        "default integer outside constraints for {relative:?}"
                    )));
                }
                Ok(definition.default.clone())
            }
            _ => type_error(relative, "int", &definition.default),
        },
        ValueKind::Float => match definition.default {
            Value::Float(number) if number.is_finite() => {
                if constraints.min_float.is_some_and(|min| number < min)
                    || constraints.max_float.is_some_and(|max| number > max)
                {
                    return Err(ConfigError::schema(format!(
                        "default float outside constraints for {relative:?}"
                    )));
                }
                Ok(definition.default.clone())
            }
            Value::Integer(number) => Ok(Value::Float(number as f64)),
            _ => type_error(relative, "float", &definition.default),
        },
        ValueKind::String => match &definition.default {
            Value::String(text) => {
                validate_string(relative, text, constraints, patterns.get(relative))?;
                Ok(definition.default.clone())
            }
            _ => type_error(relative, "string", &definition.default),
        },
        ValueKind::Enum => match &definition.default {
            Value::String(text) => {
                let values = constraints.values.as_ref().ok_or_else(|| {
                    ConfigError::schema(format!("enum {relative:?} has no values"))
                })?;
                if !values.iter().any(|candidate| candidate == text) {
                    return Err(ConfigError::schema(format!(
                        "default for enum {relative:?} is not an allowed value"
                    )));
                }
                Ok(definition.default.clone())
            }
            _ => type_error(relative, "enum", &definition.default),
        },
        ValueKind::Array => validate_array_default(definition, relative),
        ValueKind::Object => validate_object_default(definition, relative, custom, patterns),
    }
}

fn validate_array_default(definition: &KeyDefinition, relative: &str) -> Result<Value> {
    let Value::Array(items) = &definition.default else {
        return type_error(relative, "array", &definition.default);
    };
    if definition
        .constraints
        .max_items
        .is_some_and(|max| items.len() > max)
    {
        return Err(ConfigError::schema(format!(
            "default array exceeds max_items for {relative:?}"
        )));
    }
    let item_kind = definition
        .constraints
        .items
        .ok_or_else(|| ConfigError::schema(format!("array {relative:?} has no item type")))?;
    for item in items {
        let matches = match (item_kind, item) {
            (ValueKind::Bool, Value::Bool(_)) | (ValueKind::Int, Value::Integer(_)) => true,
            (ValueKind::Float, Value::Float(number)) => number.is_finite(),
            (ValueKind::Float, Value::Integer(_)) | (ValueKind::String, Value::String(_)) => true,
            _ => false,
        };
        if !matches {
            return type_error(relative, item_kind.as_str(), item);
        }
    }
    Ok(definition.default.clone())
}

fn validate_object_default(
    definition: &KeyDefinition,
    relative: &str,
    custom: bool,
    patterns: &BTreeMap<String, Regex>,
) -> Result<Value> {
    let Value::Object(fields) = &definition.default else {
        return type_error(relative, "object", &definition.default);
    };
    for key in definition.children.keys() {
        if !fields.contains_key(key) {
            return Err(ConfigError::schema(format!(
                "object default for {relative:?} is missing {key:?}"
            )));
        }
    }
    for (key, child_value) in fields {
        if let Some(child_definition) = definition.children.get(key) {
            let child_path = format!("{relative}.{key}");
            let normalized =
                validate_default_shape(child_definition, &child_path, custom, patterns)?;
            if !defaults_equivalent(child_definition, &normalized, child_value) {
                return Err(ConfigError::schema(format!(
                    "object default for {relative:?} has invalid default for {key:?}"
                )));
            }
        } else if !custom {
            return Err(ConfigError::unknown_key(format!(
                "object default has undeclared key {relative}.{key}"
            )));
        } else {
            validate_custom_value(child_value)?;
        }
    }
    Ok(definition.default.clone())
}

fn validate_string(
    relative: &str,
    text: &str,
    constraints: &Constraints,
    pattern: Option<&Regex>,
) -> Result<()> {
    if constraints.min_length.is_some_and(|min| text.len() < min)
        || constraints.max_length.is_some_and(|max| text.len() > max)
    {
        return Err(ConfigError::invalid_value(format!(
            "string length outside constraints for {relative:?}"
        )));
    }
    if pattern.is_some_and(|regex| !regex.is_match(text)) {
        return Err(ConfigError::invalid_value(format!(
            "string does not match pattern for {relative:?}"
        )));
    }
    Ok(())
}

fn validate_custom_value(value: &Value) -> Result<()> {
    if value.depth() > MAX_CUSTOM_VALUE_DEPTH {
        return Err(ConfigError::invalid_value(format!(
            "custom value depth exceeds {MAX_CUSTOM_VALUE_DEPTH}"
        )));
    }
    if value.approximate_size() > MAX_CUSTOM_VALUE_BYTES {
        return Err(ConfigError::invalid_value(format!(
            "custom value size exceeds {MAX_CUSTOM_VALUE_BYTES}"
        )));
    }
    Ok(())
}

fn collect_paths(prefix: &str, definition: &KeyDefinition, paths: &mut BTreeSet<String>) {
    paths.insert(prefix.to_string());
    for (key, child) in &definition.children {
        collect_paths(&format!("{prefix}.{key}"), child, paths);
    }
}

fn defaults_equivalent(definition: &KeyDefinition, normalized: &Value, declared: &Value) -> bool {
    if normalized == declared {
        return true;
    }
    matches!(
        (definition.kind, declared, normalized),
        (
            ValueKind::Float,
            Value::Integer(integer),
            Value::Float(number)
        ) if *number == *integer as f64
    )
}

fn type_error<T>(relative: &str, expected: &str, value: &Value) -> Result<T> {
    Err(ConfigError::invalid_value(format!(
        "expected {expected} for {relative:?}, found {}",
        value.type_name()
    )))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    fn panel_schema() -> Schema {
        Schema {
            schema_version: 1,
            namespace: Namespace::parse("config.panel").unwrap(),
            owner: ProgramId::parse("org.theos.panel").unwrap(),
            custom: false,
            keys: BTreeMap::from([
                (
                    "height".to_string(),
                    KeyDefinition::new(ValueKind::Int, Value::Integer(32)),
                ),
                (
                    "position".to_string(),
                    KeyDefinition {
                        constraints: Constraints {
                            values: Some(vec!["top".into(), "bottom".into()]),
                            ..Constraints::default()
                        },
                        ..KeyDefinition::new(ValueKind::Enum, Value::String("top".into()))
                    },
                ),
            ]),
            renames: BTreeMap::new(),
        }
    }

    #[test]
    fn schema_validation_rejects_invalid_defaults_and_values() {
        let schema = panel_schema().validate().expect("valid schema");
        assert_eq!(
            schema
                .normalize_value("height", &Value::Integer(48))
                .unwrap(),
            Value::Integer(48)
        );
        assert!(
            schema
                .normalize_value("height", &Value::String("48".into()))
                .is_err()
        );
        assert!(
            schema
                .normalize_value("missing", &Value::Integer(1))
                .is_err()
        );

        let mut invalid = panel_schema();
        invalid.keys.insert(
            "height".to_string(),
            KeyDefinition {
                constraints: Constraints {
                    min_int: Some(16),
                    max_int: Some(64),
                    ..Constraints::default()
                },
                ..KeyDefinition::new(ValueKind::Int, Value::Integer(128))
            },
        );
        assert!(invalid.validate().is_err());
    }

    #[test]
    fn pattern_validation_is_linear_time() {
        let schema = Schema {
            schema_version: 1,
            namespace: Namespace::parse("config.theme").unwrap(),
            owner: ProgramId::parse("org.theos.theme").unwrap(),
            custom: false,
            keys: BTreeMap::from([(
                "name".to_string(),
                KeyDefinition {
                    constraints: Constraints {
                        pattern: Some("^[a-z]+$".to_string()),
                        ..Constraints::default()
                    },
                    ..KeyDefinition::new(ValueKind::String, Value::String("dark".into()))
                },
            )]),
            renames: BTreeMap::new(),
        }
        .validate()
        .expect("valid schema");

        assert!(
            schema
                .normalize_value("name", &Value::String("dark".into()))
                .is_ok()
        );
        assert!(
            schema
                .normalize_value("name", &Value::String("DARK".into()))
                .is_err()
        );
    }

    #[test]
    fn integer_is_accepted_for_float_but_not_reverse() {
        let schema = Schema {
            schema_version: 1,
            namespace: Namespace::parse("config.osd").unwrap(),
            owner: ProgramId::parse("org.theos.osd").unwrap(),
            custom: false,
            keys: BTreeMap::from([(
                "scale".to_string(),
                KeyDefinition::new(ValueKind::Float, Value::Float(1.0)),
            )]),
            renames: BTreeMap::new(),
        }
        .validate()
        .expect("valid schema");

        assert_eq!(
            schema.normalize_value("scale", &Value::Integer(2)).unwrap(),
            Value::Float(2.0)
        );
        assert!(schema.normalize_value("scale", &Value::Integer(2)).is_ok());
        assert!(!matches!(
            schema.normalize_value("scale", &Value::Float(1.5)).unwrap(),
            Value::Integer(_)
        ));
    }

    fn single_schema(
        kind: ValueKind,
        default: Value,
        constraints: Constraints,
        custom: bool,
    ) -> Schema {
        Schema {
            schema_version: 1,
            namespace: Namespace::parse("config.panel").unwrap(),
            owner: ProgramId::parse("org.theos.panel").unwrap(),
            custom,
            keys: BTreeMap::from([(
                "value".to_string(),
                KeyDefinition {
                    kind,
                    default,
                    writable: true,
                    description: Some("test value".to_string()),
                    constraints,
                    children: BTreeMap::new(),
                },
            )]),
            renames: BTreeMap::new(),
        }
    }

    fn validated(
        kind: ValueKind,
        default: Value,
        constraints: Constraints,
        custom: bool,
    ) -> ValidatedSchema {
        single_schema(kind, default, constraints, custom)
            .validate()
            .expect("schema is valid")
    }

    #[test]
    fn value_kinds_and_schema_accessors_are_complete() {
        assert_eq!(ValueKind::Bool.as_str(), "bool");
        assert_eq!(ValueKind::Int.as_str(), "int");
        assert_eq!(ValueKind::Float.as_str(), "float");
        assert_eq!(ValueKind::String.as_str(), "string");
        assert_eq!(ValueKind::Enum.as_str(), "enum");
        assert_eq!(ValueKind::Array.as_str(), "array");
        assert_eq!(ValueKind::Object.as_str(), "object");

        let schema = validated(
            ValueKind::Int,
            Value::Integer(1),
            Constraints::default(),
            false,
        );
        assert_eq!(schema.namespace().as_str(), "config.panel");
        assert_eq!(schema.owner().as_str(), "org.theos.panel");
        assert!(!schema.custom());
        assert!(schema.definition("value").is_some());
        assert!(schema.definition("missing").is_none());
        assert_eq!(schema.normalized_default("value"), Some(&Value::Integer(1)));
        assert_eq!(schema.normalized_default("missing"), None);
        assert_eq!(
            schema.declared_paths(),
            BTreeSet::from(["value".to_string()])
        );
        assert_eq!(
            schema.writable_leaves(),
            BTreeSet::from(["value".to_string()])
        );

        let mut readonly = single_schema(
            ValueKind::Int,
            Value::Integer(1),
            Constraints::default(),
            false,
        );
        readonly.keys.get_mut("value").unwrap().writable = false;
        let readonly = readonly.validate().unwrap();
        assert!(readonly.writable_leaves().is_empty());
    }

    #[test]
    fn schema_validate_rejects_structural_errors() {
        let mut zero = single_schema(
            ValueKind::Int,
            Value::Integer(1),
            Constraints::default(),
            false,
        );
        zero.schema_version = 0;
        assert!(zero.validate().is_err());

        let mut meta = single_schema(
            ValueKind::Int,
            Value::Integer(1),
            Constraints::default(),
            false,
        );
        meta.namespace = Namespace::parse("meta").unwrap();
        assert!(meta.validate().is_err());

        let mut extension = single_schema(
            ValueKind::Int,
            Value::Integer(1),
            Constraints::default(),
            false,
        );
        extension.namespace = Namespace::parse("extensions.org_other").unwrap();
        assert!(extension.validate().is_err());

        let mut bad_key = single_schema(
            ValueKind::Int,
            Value::Integer(1),
            Constraints::default(),
            false,
        );
        bad_key.keys = BTreeMap::from([(
            "bad key".to_string(),
            KeyDefinition::new(ValueKind::Int, Value::Integer(1)),
        )]);
        assert!(bad_key.validate().is_err());

        for kind in [ValueKind::Enum, ValueKind::Array] {
            let schema = single_schema(kind, default_for(kind), Constraints::default(), false);
            assert!(schema.validate().is_err());
        }

        let mut bool_with_items = single_schema(
            ValueKind::Bool,
            Value::Bool(true),
            Constraints::default(),
            false,
        );
        bool_with_items
            .keys
            .get_mut("value")
            .unwrap()
            .constraints
            .max_items = Some(0);
        assert!(bool_with_items.validate().is_err());

        let mut non_string_pattern = single_schema(
            ValueKind::Int,
            Value::Integer(1),
            Constraints::default(),
            false,
        );
        non_string_pattern
            .keys
            .get_mut("value")
            .unwrap()
            .constraints
            .pattern = Some("^x$".to_string());
        assert!(non_string_pattern.validate().is_err());

        let mut bad_pattern = single_schema(
            ValueKind::String,
            Value::String("x".to_string()),
            Constraints::default(),
            false,
        );
        bad_pattern
            .keys
            .get_mut("value")
            .unwrap()
            .constraints
            .pattern = Some("[".to_string());
        assert!(bad_pattern.validate().is_err());

        let mut ranges = single_schema(
            ValueKind::Int,
            Value::Integer(1),
            Constraints::default(),
            false,
        );
        let constraints = &mut ranges.keys.get_mut("value").unwrap().constraints;
        constraints.min_int = Some(10);
        constraints.max_int = Some(5);
        constraints.min_float = Some(2.0);
        constraints.max_float = Some(1.0);
        constraints.min_length = Some(4);
        constraints.max_length = Some(2);
        assert!(ranges.validate().is_err());

        let mut nonfinite = single_schema(
            ValueKind::Float,
            Value::Float(1.0),
            Constraints::default(),
            false,
        );
        nonfinite
            .keys
            .get_mut("value")
            .unwrap()
            .constraints
            .min_float = Some(f64::NAN);
        assert!(nonfinite.validate().is_err());

        let mut rename = single_schema(
            ValueKind::Int,
            Value::Integer(1),
            Constraints::default(),
            false,
        );
        rename.renames.insert(
            ConfigPath::parse("config.other.old").unwrap(),
            ConfigPath::parse("config.panel.new").unwrap(),
        );
        assert!(rename.validate().is_err());

        let mut child = single_schema(
            ValueKind::Int,
            Value::Integer(1),
            Constraints::default(),
            false,
        );
        child.keys.get_mut("value").unwrap().children.insert(
            "bad child".to_string(),
            KeyDefinition::new(ValueKind::Int, Value::Integer(1)),
        );
        assert!(child.validate().is_err());
    }

    fn default_for(kind: ValueKind) -> Value {
        match kind {
            ValueKind::Bool => Value::Bool(true),
            ValueKind::Int => Value::Integer(1),
            ValueKind::Float => Value::Float(1.0),
            ValueKind::String => Value::String("x".to_string()),
            ValueKind::Enum => Value::String("x".to_string()),
            ValueKind::Array => Value::Array(vec![]),
            ValueKind::Object => Value::Object(BTreeMap::new()),
        }
    }

    #[test]
    fn normalization_covers_scalar_kinds_and_constraints() {
        let bool_schema = validated(
            ValueKind::Bool,
            Value::Bool(true),
            Constraints::default(),
            false,
        );
        assert!(
            bool_schema
                .normalize_value("value", &Value::Bool(false))
                .is_ok()
        );
        assert!(
            bool_schema
                .normalize_value("value", &Value::Integer(1))
                .is_err()
        );
        assert!(
            bool_schema
                .normalize_stored_value("value", &Value::Bool(true))
                .is_ok()
        );

        let int_constraints = Constraints {
            min_int: Some(1),
            max_int: Some(5),
            ..Constraints::default()
        };
        let int_schema = validated(ValueKind::Int, Value::Integer(2), int_constraints, false);
        assert!(
            int_schema
                .normalize_value("value", &Value::Integer(0))
                .is_err()
        );
        assert!(
            int_schema
                .normalize_value("value", &Value::Integer(6))
                .is_err()
        );
        assert!(
            int_schema
                .normalize_value("value", &Value::Bool(true))
                .is_err()
        );

        let float_constraints = Constraints {
            min_float: Some(1.0),
            max_float: Some(5.0),
            ..Constraints::default()
        };
        let float_schema = validated(
            ValueKind::Float,
            Value::Float(2.0),
            float_constraints,
            false,
        );
        assert!(
            float_schema
                .normalize_value("value", &Value::Float(0.0))
                .is_err()
        );
        assert!(
            float_schema
                .normalize_value("value", &Value::Float(f64::INFINITY))
                .is_err()
        );
        assert!(
            float_schema
                .normalize_value("value", &Value::Bool(true))
                .is_err()
        );

        let string_constraints = Constraints {
            min_length: Some(2),
            max_length: Some(4),
            pattern: Some("^[a-z]+$".to_string()),
            ..Constraints::default()
        };
        let string_schema = validated(
            ValueKind::String,
            Value::String("ab".to_string()),
            string_constraints,
            false,
        );
        assert!(
            string_schema
                .normalize_value("value", &Value::String("a".to_string()))
                .is_err()
        );
        assert!(
            string_schema
                .normalize_value("value", &Value::String("abcde".to_string()))
                .is_err()
        );
        assert!(
            string_schema
                .normalize_value("value", &Value::String("AB".to_string()))
                .is_err()
        );
        assert!(
            string_schema
                .normalize_value("value", &Value::Integer(1))
                .is_err()
        );

        let enum_constraints = Constraints {
            values: Some(vec!["top".to_string()]),
            ..Constraints::default()
        };
        let enum_schema = validated(
            ValueKind::Enum,
            Value::String("top".to_string()),
            enum_constraints,
            false,
        );
        assert!(
            enum_schema
                .normalize_value("value", &Value::String("top".to_string()))
                .is_ok()
        );
        assert!(
            enum_schema
                .normalize_value("value", &Value::String("bad".to_string()))
                .is_err()
        );
        assert!(
            enum_schema
                .normalize_value("value", &Value::Integer(1))
                .is_err()
        );
    }

    #[test]
    fn normalization_covers_arrays_and_objects() {
        for item_kind in [
            ValueKind::Bool,
            ValueKind::Int,
            ValueKind::Float,
            ValueKind::String,
        ] {
            let constraints = Constraints {
                items: Some(item_kind),
                max_items: Some(2),
                ..Constraints::default()
            };
            let array_schema = validated(
                ValueKind::Array,
                Value::Array(vec![default_for(item_kind)]),
                constraints,
                false,
            );
            assert!(
                array_schema
                    .normalize_value("value", &Value::Array(vec![default_for(item_kind)]))
                    .is_ok()
            );
            assert!(
                array_schema
                    .normalize_value(
                        "value",
                        &Value::Array(vec![
                            default_for(item_kind),
                            default_for(item_kind),
                            default_for(item_kind)
                        ])
                    )
                    .is_err()
            );
            assert!(
                array_schema
                    .normalize_value("value", &Value::Integer(1))
                    .is_err()
            );
        }

        let float_array = validated(
            ValueKind::Array,
            Value::Array(vec![Value::Float(1.0)]),
            Constraints {
                items: Some(ValueKind::Float),
                ..Constraints::default()
            },
            false,
        );
        assert_eq!(
            float_array
                .normalize_value("value", &Value::Array(vec![Value::Integer(2)]))
                .unwrap(),
            Value::Array(vec![Value::Float(2.0)])
        );
        assert!(
            float_array
                .normalize_value("value", &Value::Array(vec![Value::Bool(true)]))
                .is_err()
        );

        for unsupported in [ValueKind::Enum, ValueKind::Array, ValueKind::Object] {
            let schema = Schema {
                schema_version: 1,
                namespace: Namespace::parse("config.panel").unwrap(),
                owner: ProgramId::parse("org.theos.panel").unwrap(),
                custom: false,
                keys: BTreeMap::from([(
                    "value".to_string(),
                    KeyDefinition {
                        kind: ValueKind::Array,
                        default: Value::Array(vec![]),
                        writable: true,
                        description: None,
                        constraints: Constraints {
                            items: Some(unsupported),
                            ..Constraints::default()
                        },
                        children: BTreeMap::new(),
                    },
                )]),
                renames: BTreeMap::new(),
            };
            let validated = schema.validate().expect("schema structure is valid");
            assert!(
                validated
                    .normalize_value("value", &Value::Array(vec![Value::Integer(1)]))
                    .is_err()
            );
        }

        let mut object_schema = single_schema(
            ValueKind::Object,
            Value::Object(BTreeMap::from([("child".to_string(), Value::Integer(1))])),
            Constraints::default(),
            false,
        );
        object_schema
            .keys
            .get_mut("value")
            .unwrap()
            .children
            .insert(
                "child".to_string(),
                KeyDefinition::new(ValueKind::Int, Value::Integer(1)),
            );
        let object_schema = object_schema.validate().unwrap();
        let object = Value::Object(BTreeMap::from([("child".to_string(), Value::Integer(2))]));
        assert!(object_schema.normalize_value("value", &object).is_ok());
        let unknown = Value::Object(BTreeMap::from([("extra".to_string(), Value::Integer(2))]));
        assert!(object_schema.normalize_value("value", &unknown).is_err());
        assert!(
            object_schema
                .normalize_value("value", &Value::Bool(true))
                .is_err()
        );

        let custom_schema = validated(
            ValueKind::Object,
            Value::Object(BTreeMap::new()),
            Constraints::default(),
            true,
        );
        let custom = Value::Object(BTreeMap::from([("extra".to_string(), Value::Integer(2))]));
        assert!(custom_schema.normalize_value("value", &custom).is_ok());

        let free_form = validated(
            ValueKind::Int,
            Value::Integer(1),
            Constraints::default(),
            true,
        );
        assert!(
            free_form
                .normalize_value("extra", &Value::Bool(true))
                .is_ok()
        );
        let oversized = Value::String("x".repeat(MAX_CUSTOM_VALUE_BYTES + 1));
        assert!(free_form.normalize_value("extra", &oversized).is_err());
        let mut deep = Value::Bool(true);
        for _ in 0..=MAX_CUSTOM_VALUE_DEPTH {
            deep = Value::Array(vec![deep]);
        }
        assert!(free_form.normalize_value("extra", &deep).is_err());
    }

    #[test]
    fn default_validation_covers_all_kinds_and_mismatches() {
        let valid = [
            (ValueKind::Bool, Value::Bool(true)),
            (ValueKind::Int, Value::Integer(1)),
            (ValueKind::Float, Value::Integer(1)),
            (ValueKind::String, Value::String("ab".to_string())),
            (ValueKind::Enum, Value::String("top".to_string())),
            (ValueKind::Array, Value::Array(vec![Value::Integer(1)])),
            (ValueKind::Object, Value::Object(BTreeMap::new())),
        ];
        for (kind, default) in valid {
            let mut schema = single_schema(kind, default, Constraints::default(), true);
            if kind == ValueKind::Enum {
                schema.keys.get_mut("value").unwrap().constraints.values =
                    Some(vec!["top".to_string()]);
            }
            if kind == ValueKind::Array {
                schema.keys.get_mut("value").unwrap().constraints.items = Some(ValueKind::Int);
            }
            assert!(schema.validate().is_ok(), "{kind:?} default is valid");
        }

        for (kind, default) in [
            (ValueKind::Int, Value::Bool(true)),
            (ValueKind::Float, Value::Bool(true)),
            (ValueKind::String, Value::Integer(1)),
            (ValueKind::Enum, Value::Integer(1)),
            (ValueKind::Array, Value::Integer(1)),
            (ValueKind::Object, Value::Integer(1)),
        ] {
            let mut schema = single_schema(kind, default, Constraints::default(), false);
            if kind == ValueKind::Enum {
                schema.keys.get_mut("value").unwrap().constraints.values =
                    Some(vec!["top".to_string()]);
            }
            if kind == ValueKind::Array {
                schema.keys.get_mut("value").unwrap().constraints.items = Some(ValueKind::Int);
            }
            assert!(schema.validate().is_err(), "{kind:?} default is invalid");
        }

        let mut enum_schema = single_schema(
            ValueKind::Enum,
            Value::String("bad".to_string()),
            Constraints {
                values: Some(vec!["top".to_string()]),
                ..Constraints::default()
            },
            false,
        );
        assert!(enum_schema.validate().is_err());
        enum_schema.keys.get_mut("value").unwrap().default = Value::String("top".to_string());
        assert!(enum_schema.validate().is_ok());

        let mut array = single_schema(
            ValueKind::Array,
            Value::Array(vec![Value::Integer(1), Value::Integer(2)]),
            Constraints {
                items: Some(ValueKind::Int),
                max_items: Some(1),
                ..Constraints::default()
            },
            false,
        );
        assert!(array.validate().is_err());
        array.keys.get_mut("value").unwrap().default = Value::Array(vec![Value::Bool(true)]);
        array.keys.get_mut("value").unwrap().constraints.max_items = Some(2);
        assert!(array.validate().is_err());

        let mut object = single_schema(
            ValueKind::Object,
            Value::Object(BTreeMap::new()),
            Constraints::default(),
            false,
        );
        object.keys.get_mut("value").unwrap().children.insert(
            "child".to_string(),
            KeyDefinition::new(ValueKind::Int, Value::Integer(1)),
        );
        assert!(object.validate().is_err());

        let mut mismatched_object = single_schema(
            ValueKind::Object,
            Value::Object(BTreeMap::from([("child".to_string(), Value::Bool(true))])),
            Constraints::default(),
            false,
        );
        mismatched_object
            .keys
            .get_mut("value")
            .unwrap()
            .children
            .insert(
                "child".to_string(),
                KeyDefinition::new(ValueKind::Int, Value::Integer(1)),
            );
        assert!(mismatched_object.validate().is_err());

        let mut custom_object = single_schema(
            ValueKind::Object,
            Value::Object(BTreeMap::from([("extra".to_string(), Value::Integer(1))])),
            Constraints::default(),
            true,
        );
        assert!(custom_object.validate().is_ok());
        custom_object.keys.get_mut("value").unwrap().default = Value::Object(BTreeMap::from([(
            "extra".to_string(),
            Value::String("x".repeat(MAX_CUSTOM_VALUE_BYTES + 1)),
        )]));
        assert!(custom_object.validate().is_err());
    }
}
