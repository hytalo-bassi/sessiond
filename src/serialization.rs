//! Deterministic wire formats for daemon-written files.
//!
//! Overrides and schema files are compact JSON with sorted keys. The engine's
//! native `Value` stays separate from the wire representation so validation and
//! no-op detection are not affected by serialization details.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::{Number, Value as JsonValue};
use serde_saphyr::{
    DuplicateKeyPolicy, MergeKeyPolicy, NonFiniteFloatPolicy, from_str_with_options, options,
};

use crate::error::{ConfigError, Result};
use crate::layer::ConfigMap;
use crate::limits::{
    MAX_OVERRIDES_FILE_BYTES, MAX_SCHEMA_FILE_BYTES, MAX_USER_FILE_BYTES, MAX_USER_FILE_DEPTH,
    MAX_YAML_EVENTS, MAX_YAML_NODES, MAX_YAML_SCALAR_BYTES,
};
use crate::path::{ConfigPath, Namespace};
use crate::registry::ProgramId;
use crate::schema::{Constraints, KeyDefinition, Schema, ValueKind};
use crate::value::Value;

/// Schema version accepted for overrides and schema files in v1.
pub const SUPPORTED_SCHEMA_VERSION: u64 = 1;

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct OverridesFile {
    schema_version: u64,
    overrides: BTreeMap<String, JsonValue>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct SchemaFile {
    schema_version: u64,
    namespace: String,
    owner: String,
    #[serde(default)]
    custom: bool,
    keys: BTreeMap<String, KeyFile>,
    #[serde(default)]
    renames: BTreeMap<String, String>,
}

#[derive(Serialize, Deserialize)]
struct KeyFile {
    #[serde(rename = "type")]
    kind: String,
    default: JsonValue,
    #[serde(default = "default_true")]
    writable: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    description: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    min: Option<JsonValue>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    max: Option<JsonValue>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    min_length: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    max_length: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pattern: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    values: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    items: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    max_items: Option<usize>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    keys: BTreeMap<String, KeyFile>,
}

fn default_true() -> bool {
    true
}

/// Serializes the overrides layer to compact, deterministic JSON.
pub fn encode_overrides(overrides: &ConfigMap) -> Result<Vec<u8>> {
    let entries = overrides
        .iter()
        .map(|(path, value)| Ok((path.clone(), value_to_json(value)?)))
        .collect::<Result<BTreeMap<_, _>>>()?;
    let file = OverridesFile {
        schema_version: SUPPORTED_SCHEMA_VERSION,
        overrides: entries,
    };
    serde_json::to_vec(&file)
        .map_err(|error| ConfigError::invalid_config(format!("cannot encode overrides: {error}")))
}

/// Parses and validates an overrides file into a flat layer.
///
/// Invalid entries are reported by the engine when the layer is installed;
/// this function only validates the file format and value representation.
pub fn decode_overrides(bytes: &[u8]) -> Result<ConfigMap> {
    if bytes.len() > MAX_OVERRIDES_FILE_BYTES {
        return Err(ConfigError::invalid_config(
            "overrides file exceeds size limit".to_string(),
        ));
    }
    let file: OverridesFile = serde_json::from_slice(bytes)
        .map_err(|error| ConfigError::invalid_config(format!("invalid overrides JSON: {error}")))?;
    check_version(file.schema_version, "overrides")?;

    let mut entries = Vec::with_capacity(file.overrides.len());
    for (path_text, json) in file.overrides {
        let path = ConfigPath::parse(&path_text)?;
        if path.namespace()?.is_meta() {
            return Err(ConfigError::invalid_config(
                "overrides cannot contain meta keys".to_string(),
            ));
        }
        entries.push((path, json_to_value(&json)?));
    }
    Ok(ConfigMap::from_entries(entries))
}

/// Serializes a schema to compact, deterministic JSON.
pub fn encode_schema(schema: &Schema) -> Result<Vec<u8>> {
    let mut keys = BTreeMap::new();
    for (name, definition) in &schema.keys {
        keys.insert(name.clone(), key_to_file(definition)?);
    }
    let renames = schema
        .renames
        .iter()
        .map(|(old, new)| (old.as_str(), new.as_str()))
        .collect();
    let file = SchemaFile {
        schema_version: schema.schema_version,
        namespace: schema.namespace.as_str().to_string(),
        owner: schema.owner.as_str().to_string(),
        custom: schema.custom,
        keys,
        renames,
    };
    serde_json::to_vec(&file)
        .map_err(|error| ConfigError::schema(format!("cannot encode schema: {error}")))
}

/// Parses and structurally validates a schema file.
///
/// `schema_version` here is the per-namespace migration version from §6.6, so
/// values above `SUPPORTED_SCHEMA_VERSION` are valid upgrades rather than an
/// unsupported wire format. The caller must still call [`Schema::validate`]
/// through the engine, because schema validation compiles patterns and checks
/// defaults against constraints.
pub fn decode_schema(bytes: &[u8]) -> Result<Schema> {
    if bytes.len() > MAX_SCHEMA_FILE_BYTES {
        return Err(ConfigError::schema(
            "schema file exceeds size limit".to_string(),
        ));
    }
    let file: SchemaFile = serde_json::from_slice(bytes)
        .map_err(|error| ConfigError::schema(format!("invalid schema JSON: {error}")))?;
    if file.schema_version == 0 {
        return Err(ConfigError::schema(
            "schema schema_version must be greater than zero".to_string(),
        ));
    }

    let namespace = Namespace::parse(&file.namespace)?;
    let owner = ProgramId::parse(&file.owner)?;
    let mut keys = BTreeMap::new();
    for (name, key) in file.keys {
        keys.insert(name.clone(), key_from_file(&name, key)?);
    }
    let mut renames = BTreeMap::new();
    for (old, new) in file.renames {
        renames.insert(ConfigPath::parse(&old)?, ConfigPath::parse(&new)?);
    }
    Ok(Schema {
        schema_version: file.schema_version,
        namespace,
        owner,
        custom: file.custom,
        keys,
        renames,
    })
}

fn check_version(version: u64, kind: &str) -> Result<()> {
    if version == 0 {
        return Err(ConfigError::invalid_config(format!(
            "{kind} schema_version must be greater than zero"
        )));
    }
    if version > SUPPORTED_SCHEMA_VERSION {
        return Err(ConfigError::unsupported(format!(
            "{kind} schema_version {version} is newer than supported version {SUPPORTED_SCHEMA_VERSION}"
        )));
    }
    Ok(())
}

/// Parses a complete user YAML file into a flat layer.
///
/// The parser is configured for strict YAML 1.2 Core behavior: legacy boolean
/// spellings stay strings, duplicate keys and custom tags are rejected, and
/// anchors and aliases exceed a zero budget. Byte and structural limits are
/// applied before any value reaches the engine.
pub fn decode_user_yaml(bytes: &[u8]) -> Result<ConfigMap> {
    if bytes.len() > MAX_USER_FILE_BYTES {
        return Err(ConfigError::invalid_config(
            "user file exceeds size limit".to_string(),
        ));
    }
    let text = std::str::from_utf8(bytes)
        .map_err(|error| ConfigError::invalid_config(format!("user file is not UTF-8: {error}")))?;
    let root: JsonValue = from_str_with_options(text, yaml_options()).map_err(|error| {
        ConfigError::invalid_config(format!("invalid user YAML: {}", error.without_snippet()))
    })?;
    let object = root.as_object().ok_or_else(|| {
        ConfigError::invalid_config("user file root must be a mapping".to_string())
    })?;
    for key in object.keys() {
        if key != "schema_version" && key != "config" {
            return Err(ConfigError::invalid_config(format!(
                "unknown top-level key {key:?} in user file"
            )));
        }
    }
    let version = object
        .get("schema_version")
        .ok_or_else(|| ConfigError::invalid_config("user file needs schema_version".to_string()))?
        .as_u64()
        .ok_or_else(|| {
            ConfigError::invalid_config("user file schema_version must be an integer".to_string())
        })?;
    check_version(version, "user config")?;

    let config = object
        .get("config")
        .cloned()
        .unwrap_or_else(|| JsonValue::Object(serde_json::Map::new()));
    if !config.is_object() {
        return Err(ConfigError::invalid_config(
            "user file config must be a mapping".to_string(),
        ));
    }
    let mut root_fields = serde_json::Map::new();
    root_fields.insert("config".to_string(), config);
    let root_value = JsonValue::Object(root_fields);
    ConfigMap::from_nested(&json_to_value(&root_value)?)
}

fn yaml_options() -> serde_saphyr::Options {
    options! {
        strict_booleans: true,
        reject_unsupported_tags: true,
        duplicate_keys: DuplicateKeyPolicy::Error,
        merge_keys: MergeKeyPolicy::Error,
        legacy_octal_numbers: false,
        leading_zero_numbers_as_strings: true,
        underscored_numbers_as_strings: true,
        non_finite_float_policy: NonFiniteFloatPolicy::Reject,
        budget: serde_saphyr::budget! {
            max_anchors: 0,
            max_aliases: 0,
            max_depth: MAX_USER_FILE_DEPTH,
            max_nodes: MAX_YAML_NODES,
            max_events: MAX_YAML_EVENTS,
            max_total_scalar_bytes: MAX_YAML_SCALAR_BYTES,
            max_documents: 1,
        },
    }
}

fn key_from_file(name: &str, file: KeyFile) -> Result<KeyDefinition> {
    let kind = parse_kind(&file.kind)?;
    let default = json_to_value(&file.default)?;
    let mut constraints = Constraints {
        min_length: file.min_length,
        max_length: file.max_length,
        pattern: file.pattern,
        values: file.values,
        items: file.items.as_deref().map(parse_kind).transpose()?,
        max_items: file.max_items,
        ..Constraints::default()
    };
    apply_bound(name, &kind, file.min.as_ref(), true, &mut constraints)?;
    apply_bound(name, &kind, file.max.as_ref(), false, &mut constraints)?;

    let mut children = BTreeMap::new();
    for (child_name, child) in file.keys {
        children.insert(child_name.clone(), key_from_file(&child_name, child)?);
    }
    Ok(KeyDefinition {
        kind,
        default,
        writable: file.writable,
        description: file.description,
        constraints,
        children,
    })
}

fn apply_bound(
    name: &str,
    kind: &ValueKind,
    bound: Option<&JsonValue>,
    is_min: bool,
    constraints: &mut Constraints,
) -> Result<()> {
    let Some(bound) = bound else {
        return Ok(());
    };
    let label = if is_min { "min" } else { "max" };
    match bound {
        JsonValue::Number(number) if number.is_i64() || number.is_u64() => {
            let integer = number
                .as_i64()
                .or_else(|| number.as_u64().and_then(|value| i64::try_from(value).ok()))
                .ok_or_else(|| {
                    ConfigError::schema(format!("{label} for {name:?} is out of range"))
                })?;
            if *kind == ValueKind::Float {
                if is_min {
                    constraints.min_float = Some(integer as f64);
                } else {
                    constraints.max_float = Some(integer as f64);
                }
            } else if *kind == ValueKind::Int {
                if is_min {
                    constraints.min_int = Some(integer);
                } else {
                    constraints.max_int = Some(integer);
                }
            } else {
                return Err(ConfigError::schema(format!(
                    "{label} is only valid for numeric keys, not {name:?}"
                )));
            }
        }
        JsonValue::Number(number) => {
            let float = number.as_f64().ok_or_else(|| {
                ConfigError::schema(format!("{label} for {name:?} is not a number"))
            })?;
            if !float.is_finite() || *kind != ValueKind::Float {
                return Err(ConfigError::schema(format!(
                    "{label} for {name:?} must be a finite float"
                )));
            }
            if is_min {
                constraints.min_float = Some(float);
            } else {
                constraints.max_float = Some(float);
            }
        }
        _ => {
            return Err(ConfigError::schema(format!(
                "{label} for {name:?} must be a number"
            )));
        }
    }
    Ok(())
}

fn key_to_file(definition: &KeyDefinition) -> Result<KeyFile> {
    let constraints = &definition.constraints;
    let min = match definition.kind {
        ValueKind::Int => constraints.min_int.map(JsonValue::from),
        ValueKind::Float => finite_number(constraints.min_float)?,
        _ => None,
    };
    let max = match definition.kind {
        ValueKind::Int => constraints.max_int.map(JsonValue::from),
        ValueKind::Float => finite_number(constraints.max_float)?,
        _ => None,
    };
    let mut children = BTreeMap::new();
    for (child_name, child) in &definition.children {
        children.insert(child_name.clone(), key_to_file(child)?);
    }
    Ok(KeyFile {
        kind: definition.kind.as_str().to_string(),
        default: value_to_json(&definition.default)?,
        writable: definition.writable,
        description: definition.description.clone(),
        min,
        max,
        min_length: constraints.min_length,
        max_length: constraints.max_length,
        pattern: constraints.pattern.clone(),
        values: constraints.values.clone(),
        items: constraints.items.map(|kind| kind.as_str().to_string()),
        max_items: constraints.max_items,
        keys: children,
    })
}

fn finite_number(number: Option<f64>) -> Result<Option<JsonValue>> {
    let Some(number) = number else {
        return Ok(None);
    };
    let number = Number::from_f64(number).ok_or_else(|| {
        ConfigError::schema("schema contains a non-finite numeric constraint".to_string())
    })?;
    Ok(Some(JsonValue::Number(number)))
}

fn parse_kind(name: &str) -> Result<ValueKind> {
    match name {
        "bool" => Ok(ValueKind::Bool),
        "int" => Ok(ValueKind::Int),
        "float" => Ok(ValueKind::Float),
        "string" => Ok(ValueKind::String),
        "enum" => Ok(ValueKind::Enum),
        "array" => Ok(ValueKind::Array),
        "object" => Ok(ValueKind::Object),
        _ => Err(ConfigError::schema(format!("unknown value type {name:?}"))),
    }
}

fn value_to_json(value: &Value) -> Result<JsonValue> {
    match value {
        Value::Bool(flag) => Ok(JsonValue::Bool(*flag)),
        Value::Integer(number) => Ok(JsonValue::Number(Number::from(*number))),
        Value::Float(number) => {
            let number = Number::from_f64(*number).ok_or_else(|| {
                ConfigError::invalid_value("configuration floats must be finite".to_string())
            })?;
            Ok(JsonValue::Number(number))
        }
        Value::String(text) => Ok(JsonValue::String(text.clone())),
        Value::Array(items) => items
            .iter()
            .map(value_to_json)
            .collect::<Result<Vec<_>>>()
            .map(JsonValue::Array),
        Value::Object(fields) => fields
            .iter()
            .map(|(key, value)| Ok((key.clone(), value_to_json(value)?)))
            .collect::<Result<BTreeMap<_, _>>>()
            .map(|fields| JsonValue::Object(fields.into_iter().collect())),
    }
}

fn json_to_value(json: &JsonValue) -> Result<Value> {
    json_to_value_at_depth(json, 1)
}

fn json_to_value_at_depth(json: &JsonValue, depth: usize) -> Result<Value> {
    if depth > MAX_USER_FILE_DEPTH {
        return Err(ConfigError::invalid_config(format!(
            "value nesting exceeds {MAX_USER_FILE_DEPTH}"
        )));
    }
    match json {
        JsonValue::Null => Err(ConfigError::invalid_config(
            "null values are not supported".to_string(),
        )),
        JsonValue::Bool(flag) => Ok(Value::Bool(*flag)),
        JsonValue::Number(number) => {
            if let Some(integer) = number.as_i64() {
                Ok(Value::Integer(integer))
            } else if let Some(integer) = number.as_u64() {
                let integer = i64::try_from(integer).map_err(|_| {
                    ConfigError::invalid_config("integer value is out of range".to_string())
                })?;
                Ok(Value::Integer(integer))
            } else {
                let float = number.as_f64().ok_or_else(|| {
                    ConfigError::invalid_config("number cannot be represented".to_string())
                })?;
                if !float.is_finite() {
                    return Err(ConfigError::invalid_config(
                        "floats must be finite".to_string(),
                    ));
                }
                Ok(Value::Float(float))
            }
        }
        JsonValue::String(text) => Ok(Value::String(text.clone())),
        JsonValue::Array(items) => items
            .iter()
            .map(|item| json_to_value_at_depth(item, depth + 1))
            .collect::<Result<Vec<_>>>()
            .map(Value::Array),
        JsonValue::Object(fields) => fields
            .iter()
            .map(|(key, value)| Ok((key.clone(), json_to_value_at_depth(value, depth + 1)?)))
            .collect::<Result<BTreeMap<_, _>>>()
            .map(Value::Object),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn overrides_json_round_trips_deterministically() {
        let path = ConfigPath::parse("config.panel.height").unwrap();
        let layer = ConfigMap::from_entries([(path.clone(), Value::Integer(48))]);
        let bytes = encode_overrides(&layer).unwrap();
        assert_eq!(
            bytes,
            encode_overrides(&decode_overrides(&bytes).unwrap()).unwrap()
        );
        assert_eq!(
            String::from_utf8(bytes).unwrap(),
            "{\"schema_version\":1,\"overrides\":{\"config.panel.height\":48}}"
        );
    }

    #[test]
    fn schema_json_round_trips_deterministically() {
        let schema = Schema {
            schema_version: SUPPORTED_SCHEMA_VERSION,
            namespace: Namespace::parse("config.panel").unwrap(),
            owner: ProgramId::parse("org.theos.panel").unwrap(),
            custom: false,
            keys: BTreeMap::from([(
                "height".to_string(),
                KeyDefinition::new(ValueKind::Int, Value::Integer(32)),
            )]),
            renames: BTreeMap::new(),
        };
        schema.validate().unwrap();
        let bytes = encode_schema(&schema).unwrap();
        let decoded = decode_schema(&bytes).unwrap();
        decoded.validate().unwrap();
        assert_eq!(decoded, schema);
        assert_eq!(bytes, encode_schema(&decoded).unwrap());
    }

    #[test]
    fn newer_wire_versions_are_rejected() {
        let bytes = br#"{"schema_version":2,"overrides":{}}"#;
        assert_eq!(
            decode_overrides(bytes).unwrap_err().code,
            crate::error::ErrorCode::UnsupportedProtocol
        );
    }

    #[test]
    fn schema_migration_versions_above_wire_version_are_accepted() {
        let schema = Schema {
            schema_version: SUPPORTED_SCHEMA_VERSION + 7,
            namespace: Namespace::parse("config.panel").unwrap(),
            owner: ProgramId::parse("org.theos.panel").unwrap(),
            custom: false,
            keys: BTreeMap::from([(
                "height".to_string(),
                KeyDefinition::new(ValueKind::Int, Value::Integer(32)),
            )]),
            renames: BTreeMap::new(),
        };
        let bytes = encode_schema(&schema).unwrap();
        let decoded = decode_schema(&bytes).unwrap();
        assert_eq!(decoded.schema_version, schema.schema_version);
        decoded.validate().unwrap();
    }

    fn schema_json(body: &str) -> Vec<u8> {
        format!("{{\"schema_version\":1,\"namespace\":\"config.panel\",\"owner\":\"org.theos.panel\",{body}}}")
            .into_bytes()
    }

    #[test]
    fn overrides_validation_covers_size_format_and_value_errors() {
        assert!(decode_overrides(&vec![b' '; MAX_OVERRIDES_FILE_BYTES + 1]).is_err());
        assert!(decode_overrides(b"not json").is_err());
        assert!(decode_overrides(br#"{"schema_version":0,"overrides":{}}"#).is_err());
        assert!(decode_overrides(br#"{"schema_version":1,"overrides":{"bad..path":1}}"#).is_err());
        assert!(
            decode_overrides(br#"{"schema_version":1,"overrides":{"meta.version":1}}"#).is_err()
        );
        assert!(
            decode_overrides(br#"{"schema_version":1,"overrides":{"config.panel.x":null}}"#)
                .is_err()
        );
        assert!(
            decode_overrides(
                br#"{"schema_version":1,"overrides":{"config.panel.x":true},"extra":1}"#
            )
            .is_err()
        );

        let path = ConfigPath::parse("config.panel.float").unwrap();
        let layer = ConfigMap::from_entries([(path, Value::Float(f64::NAN))]);
        assert!(encode_overrides(&layer).is_err());
    }

    #[test]
    fn schema_file_validation_covers_bounds_and_nested_keys() {
        assert!(decode_schema(&vec![b' '; MAX_SCHEMA_FILE_BYTES + 1]).is_err());
        assert!(decode_schema(b"not json").is_err());
        assert!(decode_schema(br#"{"schema_version":0,"namespace":"config.panel","owner":"org.theos.panel","keys":{}}"#).is_err());
        assert!(
            decode_schema(
                br#"{"schema_version":1,"namespace":"bad","owner":"org.theos.panel","keys":{}}"#
            )
            .is_err()
        );
        assert!(
            decode_schema(
                br#"{"schema_version":1,"namespace":"config.panel","owner":"bad owner","keys":{}}"#
            )
            .is_err()
        );
        assert!(
            decode_schema(&schema_json(
                r#""keys":{"value":{"type":"mystery","default":1}}"#
            ))
            .is_err()
        );
        assert!(
            decode_schema(&schema_json(
                r#""keys":{"value":{"type":"array","default":[],"items":"mystery"}}"#
            ))
            .is_err()
        );
        assert!(
            decode_schema(&schema_json(
                r#""keys":{"value":{"type":"int","default":1,"min":"low"}}"#
            ))
            .is_err()
        );
        assert!(
            decode_schema(&schema_json(
                r#""keys":{"value":{"type":"int","default":1,"min":1.5}}"#
            ))
            .is_err()
        );
        assert!(
            decode_schema(&schema_json(
                r#""keys":{"value":{"type":"bool","default":true,"min":1}}"#
            ))
            .is_err()
        );
        assert!(
            decode_schema(&schema_json(
                r#""keys":{"value":{"type":"float","default":1.0,"min":1.5,"max":2.5}}"#
            ))
            .is_ok()
        );
        assert!(
            decode_schema(&schema_json(
                r#""keys":{"value":{"type":"int","default":1,"min":0,"max":5}}"#
            ))
            .is_ok()
        );

        let nested = decode_schema(&schema_json(
            r#""keys":{"value":{"type":"object","default":{"child":1},"keys":{"child":{"type":"int","default":1}}}},"renames":{"config.panel.old":"config.panel.new"}"#,
        ))
        .expect("nested schema decodes");
        assert!(nested.keys["value"].children.contains_key("child"));
        assert_eq!(nested.renames.len(), 1);
        assert!(
            decode_schema(&schema_json(
                r#""keys":{},"renames":{"bad..old":"config.panel.new"}"#
            ))
            .is_err()
        );

        let mut nonfinite =
            schema_json(r#""keys":{"value":{"type":"float","default":1.0,"min":1.5}}"#);
        nonfinite.extend_from_slice(br#""#);
        let mut schema: Schema = decode_schema(&nonfinite).unwrap();
        schema.keys.get_mut("value").unwrap().constraints.min_float = Some(f64::NAN);
        assert!(encode_schema(&schema).is_err());
    }

    #[test]
    fn user_yaml_validation_covers_size_and_structure_errors() {
        assert!(decode_user_yaml(&vec![b' '; MAX_USER_FILE_BYTES + 1]).is_err());
        assert!(decode_user_yaml(&[0xff, 0xfe]).is_err());
        assert!(decode_user_yaml(b"- item").is_err());
        assert!(decode_user_yaml(b"schema_version: 1\nunknown: 1\n").is_err());
        assert!(decode_user_yaml(b"config:\n  panel:\n    height: 1\n").is_err());
        assert!(decode_user_yaml(b"schema_version: low\n").is_err());
        assert!(decode_user_yaml(b"schema_version: 0\n").is_err());
        assert!(decode_user_yaml(b"schema_version: 2\n").is_err());
        assert!(decode_user_yaml(b"schema_version: 1\nconfig: 4\n").is_err());
        assert!(decode_user_yaml(b"schema_version: 1\nconfig: [unclosed\n").is_err());

        let valid = decode_user_yaml(b"schema_version: 1\nconfig:\n  panel:\n    height: 48\n")
            .expect("valid YAML decodes");
        assert_eq!(
            valid.get(&ConfigPath::parse("config.panel.height").unwrap()),
            Some(&Value::Integer(48))
        );
        let no_config = decode_user_yaml(b"schema_version: 1\n").expect("empty config is valid");
        assert_eq!(no_config.len(), 1);
    }

    #[test]
    fn json_value_conversion_covers_numeric_and_nesting_limits() {
        let huge = JsonValue::Number(Number::from(u64::MAX));
        assert!(json_to_value(&huge).is_err());
        let float = JsonValue::Number(Number::from_f64(1.5).unwrap());
        assert_eq!(json_to_value(&float).unwrap(), Value::Float(1.5));

        let mut deep = JsonValue::Bool(true);
        for _ in 0..=MAX_USER_FILE_DEPTH {
            deep = JsonValue::Array(vec![deep]);
        }
        assert!(json_to_value(&deep).is_err());

        let object = JsonValue::Object(
            BTreeMap::from([("child".to_string(), JsonValue::Bool(true))])
                .into_iter()
                .collect(),
        );
        assert_eq!(
            json_to_value(&object).unwrap(),
            Value::Object(BTreeMap::from([("child".to_string(), Value::Bool(true))]))
        );
    }
}
