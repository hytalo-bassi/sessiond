//! D-Bus protocol adapter for Theos Session Manager.
//!
//! This module translates between native D-Bus values and the in-process
//! configuration model. It deliberately contains no configuration rules: all
//! validation, ownership and mutation decisions remain in [`crate::engine`]
//! and [`crate::persistence`]. The daemon in [`service`] uses these helpers to
//! keep its method handlers thin.

use std::collections::BTreeMap;

use zbus::{DBusError, OwnedVariant, Variant};

use crate::error::{ConfigError, ErrorCode, Result};
use crate::limits::MAX_CUSTOM_VALUE_DEPTH;
use crate::path::{ConfigPath, Namespace};
use crate::schema::{Constraints, KeyDefinition, Schema, ValueKind};
use crate::value::Value;

pub mod client;
pub mod service;

pub use client::{
    ClientError, ConfigChange, KeyRead, MutationOutcome, SessionClient, Snapshot, mutation_options,
};
pub use service::{SessionDaemon, serve, serve_on};

/// D-Bus service name from architecture §9.1.
pub const SERVICE_NAME: &str = "org.theos.Session1";
/// Manager object path from architecture §9.1.
pub const OBJECT_PATH: &str = "/org/theos/Session1/Manager";
/// Manager interface name from architecture §9.1.
pub const MANAGER_INTERFACE: &str = "org.theos.Session1.Manager";
/// Config interface name from architecture §9.1.
pub const CONFIG_INTERFACE: &str = "org.theos.Session1.Config";
/// Registry interface name from architecture §9.1.
pub const REGISTRY_INTERFACE: &str = "org.theos.Session1.Registry";
/// Public error prefix from architecture §9.5.
pub const ERROR_PREFIX: &str = "org.theos.Session1.Error";

/// Maximum accepted request payload, from architecture §15.2.
pub const MAX_DBUS_REQUEST_BYTES: usize = 64 * 1024;
/// Maximum returned snapshot payload, from architecture §15.2.
pub const MAX_DBUS_SNAPSHOT_BYTES: usize = 1024 * 1024;
/// Maximum items in one untrusted D-Bus array or dictionary.
///
/// Schema constraints may lower this limit, but the adapter applies this bound
/// before allocation so a malformed message cannot create an unbounded map.
pub const MAX_DBUS_COLLECTION_ITEMS: usize = 4096;

/// Wire representation of `a{sv}`.
pub type WireMap = BTreeMap<String, OwnedVariant>;

/// Stable D-Bus errors for the protocol described in architecture §9.5.
#[derive(DBusError, Debug)]
#[zbus(prefix = "org.theos.Session1.Error")]
pub enum SessionError {
    /// Passes through transport errors without inventing a protocol code.
    #[zbus(error)]
    ZBus(zbus::Error),
    #[zbus(name = "INVALID_CONFIG")]
    InvalidConfig(String),
    #[zbus(name = "SCHEMA_VALIDATION_FAILED")]
    SchemaValidationFailed(String),
    #[zbus(name = "UNKNOWN_KEY")]
    UnknownKey(String),
    #[zbus(name = "READ_ONLY_KEY")]
    ReadOnlyKey(String),
    #[zbus(name = "INVALID_VALUE")]
    InvalidValue(String),
    #[zbus(name = "REVISION_CONFLICT")]
    RevisionConflict(String),
    #[zbus(name = "PERSISTENCE_FAILED")]
    PersistenceFailed(String),
    #[zbus(name = "RELOAD_FAILED")]
    ReloadFailed(String),
    #[zbus(name = "RATE_LIMITED")]
    RateLimited(String),
    #[zbus(name = "UNSUPPORTED_PROTOCOL")]
    UnsupportedProtocol(String),
    #[zbus(name = "NAMESPACE_CONFLICT")]
    NamespaceConflict(String),
}

impl From<ConfigError> for SessionError {
    fn from(error: ConfigError) -> Self {
        match error.code {
            ErrorCode::InvalidConfig => Self::InvalidConfig(error.message),
            ErrorCode::SchemaValidationFailed => Self::SchemaValidationFailed(error.message),
            ErrorCode::UnknownKey => Self::UnknownKey(error.message),
            ErrorCode::ReadOnlyKey => Self::ReadOnlyKey(error.message),
            ErrorCode::InvalidValue => Self::InvalidValue(error.message),
            ErrorCode::RevisionConflict => Self::RevisionConflict(error.message),
            ErrorCode::NamespaceConflict => Self::NamespaceConflict(error.message),
            ErrorCode::UnsupportedProtocol => Self::UnsupportedProtocol(error.message),
            ErrorCode::PersistenceFailed => Self::PersistenceFailed(error.message),
            ErrorCode::ReloadFailed => Self::ReloadFailed(error.message),
            ErrorCode::RateLimited => Self::RateLimited(error.message),
        }
    }
}

impl SessionError {
    /// Returns the stable code name for tests and diagnostics.
    pub fn code(&self) -> &'static str {
        match self {
            Self::ZBus(_) => "ZBUS",
            Self::InvalidConfig(_) => "INVALID_CONFIG",
            Self::SchemaValidationFailed(_) => "SCHEMA_VALIDATION_FAILED",
            Self::UnknownKey(_) => "UNKNOWN_KEY",
            Self::ReadOnlyKey(_) => "READ_ONLY_KEY",
            Self::InvalidValue(_) => "INVALID_VALUE",
            Self::RevisionConflict(_) => "REVISION_CONFLICT",
            Self::PersistenceFailed(_) => "PERSISTENCE_FAILED",
            Self::ReloadFailed(_) => "RELOAD_FAILED",
            Self::RateLimited(_) => "RATE_LIMITED",
            Self::UnsupportedProtocol(_) => "UNSUPPORTED_PROTOCOL",
            Self::NamespaceConflict(_) => "NAMESPACE_CONFLICT",
        }
    }
}

fn wire_error(error: zbus::Error) -> ConfigError {
    ConfigError::invalid_value(format!("invalid D-Bus value: {error}"))
}

/// Unwraps D-Bus `v` containers produced by `OwnedVariant` dictionaries.
///
/// `a{sv}` values arrive as variants whose payload is itself a variant; the
/// configuration model has only one variant layer, so adapter helpers normalize
/// that representation before decoding.
fn unwrap_variant<'a, 'v>(variant: &'a Variant<'v>) -> &'a Variant<'v> {
    let mut current = variant;
    while let Variant::Variant(inner) = current {
        current = inner;
    }
    current
}

/// Converts one native D-Bus variant into a bounded configuration value.
///
/// Integer widths accepted by D-Bus are normalized to the engine's `i64`.
/// Nested variants, file descriptors and object paths are rejected because the
/// configuration model has no representation for them.
pub fn value_from_variant(variant: &Variant<'_>) -> Result<Value> {
    let variant = unwrap_variant(variant);
    check_variant_depth(variant, 0)?;
    match variant {
        Variant::Bool(value) => Ok(Value::Bool(*value)),
        Variant::I16(value) => Ok(Value::Integer(i64::from(*value))),
        Variant::U16(value) => Ok(Value::Integer(i64::from(*value))),
        Variant::I32(value) => Ok(Value::Integer(i64::from(*value))),
        Variant::U32(value) => Ok(Value::Integer(i64::from(*value))),
        Variant::I64(value) => Ok(Value::Integer(*value)),
        Variant::U64(value) => i64::try_from(*value)
            .map(Value::Integer)
            .map_err(|_| ConfigError::invalid_value("integer is too large".to_string())),
        Variant::F64(value) if value.is_finite() => Ok(Value::Float(*value)),
        Variant::F64(_) => Err(ConfigError::invalid_value(
            "non-finite float is not a configuration value".to_string(),
        )),
        Variant::Str(value) => Ok(Value::String(value.to_string())),
        Variant::Array(array) => {
            if array.len() > MAX_DBUS_COLLECTION_ITEMS {
                return Err(ConfigError::invalid_value(
                    "D-Bus array exceeds item limit".to_string(),
                ));
            }
            let mut items = Vec::with_capacity(array.len());
            for item in array.inner() {
                items.push(value_from_variant(item)?);
            }
            Ok(Value::Array(items))
        }
        Variant::Dict(dict) => {
            if dict.iter().count() > MAX_DBUS_COLLECTION_ITEMS {
                return Err(ConfigError::invalid_value(
                    "D-Bus dictionary exceeds item limit".to_string(),
                ));
            }
            let mut fields = BTreeMap::new();
            for (key, value) in dict.iter() {
                let key = String::try_from(key).map_err(wire_error)?;
                fields.insert(key, value_from_variant(value)?);
            }
            Ok(Value::Object(fields))
        }
        _ => Err(ConfigError::invalid_value(format!(
            "unsupported D-Bus type {}",
            variant.value_signature()
        ))),
    }
}

/// Converts a configuration value into a native D-Bus variant.
pub fn owned_variant_from_value(value: &Value) -> Result<OwnedVariant> {
    let variant = match value {
        Value::Bool(value) => Variant::Bool(*value),
        Value::Integer(value) => Variant::I64(*value),
        Value::Float(value) => Variant::F64(*value),
        Value::String(value) => Variant::new(value.as_str()),
        Value::Array(items) => {
            if items.len() > MAX_DBUS_COLLECTION_ITEMS {
                return Err(ConfigError::invalid_value(
                    "configuration array exceeds item limit".to_string(),
                ));
            }
            let mut variants = Vec::with_capacity(items.len());
            for item in items {
                variants.push(owned_variant_from_value(item)?);
            }
            Variant::from(variants)
        }
        Value::Object(fields) => {
            if fields.len() > MAX_DBUS_COLLECTION_ITEMS {
                return Err(ConfigError::invalid_value(
                    "configuration object exceeds item limit".to_string(),
                ));
            }
            let mut entries = BTreeMap::new();
            for (key, value) in fields {
                entries.insert(key.clone(), owned_variant_from_value(value)?);
            }
            Variant::from(entries)
        }
    };
    OwnedVariant::try_from(variant).map_err(wire_error)
}

/// Converts a flat configuration map into the `a{sv}` shape used by D-Bus.
pub fn config_map_to_wire(map: &crate::layer::ConfigMap) -> Result<WireMap> {
    map.iter()
        .map(|(path, value)| Ok((path.clone(), owned_variant_from_value(value)?)))
        .collect()
}

/// Returns the entries of a D-Bus dictionary with string keys.
fn wire_map<'a>(variant: &'a Variant<'a>) -> Result<BTreeMap<String, &'a Variant<'a>>> {
    let Variant::Dict(dict) = variant else {
        return Err(ConfigError::invalid_value(
            "expected an a{sv} dictionary".to_string(),
        ));
    };
    if dict.iter().count() > MAX_DBUS_COLLECTION_ITEMS {
        return Err(ConfigError::invalid_value(
            "D-Bus dictionary exceeds item limit".to_string(),
        ));
    }
    let mut entries = BTreeMap::new();
    for (key, value) in dict.iter() {
        let key = String::try_from(key).map_err(wire_error)?;
        entries.insert(key, unwrap_variant(value));
    }
    Ok(entries)
}

fn expect_string(variant: &Variant<'_>) -> Result<String> {
    String::try_from(unwrap_variant(variant)).map_err(wire_error)
}

fn expect_bool(variant: &Variant<'_>) -> Result<bool> {
    bool::try_from(unwrap_variant(variant)).map_err(wire_error)
}

fn expect_u64(variant: &Variant<'_>) -> Result<u64> {
    let variant = unwrap_variant(variant);
    u64::try_from(variant)
        .or_else(|_| {
            i64::try_from(variant)
                .and_then(|value| u64::try_from(value).map_err(|_| zbus::Error::IncorrectType))
        })
        .map_err(wire_error)
}

fn expect_usize(variant: &Variant<'_>) -> Result<usize> {
    usize::try_from(expect_u64(variant)?)
        .map_err(|_| ConfigError::invalid_value("integer is too large".to_string()))
}

fn expect_string_array(variant: &Variant<'_>) -> Result<Vec<String>> {
    let Variant::Array(array) = variant else {
        return Err(ConfigError::invalid_value(
            "expected an array of strings".to_string(),
        ));
    };
    if array.len() > MAX_DBUS_COLLECTION_ITEMS {
        return Err(ConfigError::invalid_value(
            "D-Bus array exceeds item limit".to_string(),
        ));
    }
    array.inner().iter().map(expect_string).collect()
}

fn check_variant_depth(variant: &Variant<'_>, depth: usize) -> Result<()> {
    if depth > MAX_CUSTOM_VALUE_DEPTH {
        return Err(ConfigError::invalid_value(
            "D-Bus value exceeds depth limit".to_string(),
        ));
    }
    match variant {
        Variant::Variant(inner) => check_variant_depth(inner, depth + 1)?,
        Variant::Array(array) => {
            for item in array.inner() {
                check_variant_depth(item, depth + 1)?;
            }
        }
        Variant::Dict(dict) => {
            for (_, value) in dict.iter() {
                check_variant_depth(value, depth + 1)?;
            }
        }
        _ => {}
    }
    Ok(())
}

fn variant_size(variant: &Variant<'_>) -> usize {
    match variant {
        Variant::Str(value) => value.len(),
        Variant::Variant(inner) => variant_size(inner),
        Variant::Array(array) => 16 + array.inner().iter().map(variant_size).sum::<usize>(),
        Variant::Dict(dict) => {
            16 + dict
                .iter()
                .map(|(key, value)| variant_size(key) + variant_size(value))
                .sum::<usize>()
        }
        _ => 16,
    }
}

/// Rejects an oversized inbound payload before it is converted or stored.
pub fn ensure_request_bound(name: &str, variant: &Variant<'_>) -> Result<()> {
    let size = variant_size(variant);
    if size > MAX_DBUS_REQUEST_BYTES {
        return Err(ConfigError::rate_limited(format!(
            "{name} exceeds the {MAX_DBUS_REQUEST_BYTES} byte request limit"
        )));
    }
    Ok(())
}

/// Rejects an `a{sv}` payload before it is decoded or stored.
pub fn ensure_wire_map_bound(name: &str, map: &WireMap) -> Result<()> {
    let size = map
        .iter()
        .map(|(key, value)| key.len() + variant_size(value))
        .sum::<usize>();
    if size > MAX_DBUS_REQUEST_BYTES {
        return Err(ConfigError::rate_limited(format!(
            "{name} exceeds the {MAX_DBUS_REQUEST_BYTES} byte request limit"
        )));
    }
    Ok(())
}

/// Rejects an oversized snapshot namespace filter before it reaches the worker.
pub fn ensure_namespace_filter_bound(name: &str, namespaces: &[String]) -> Result<()> {
    let size = namespaces
        .iter()
        .map(|namespace| namespace.len() + 16)
        .sum::<usize>();
    if size > MAX_DBUS_REQUEST_BYTES {
        return Err(ConfigError::rate_limited(format!(
            "{name} exceeds the {MAX_DBUS_REQUEST_BYTES} byte request limit"
        )));
    }
    Ok(())
}

/// Rejects a snapshot that would exceed the protocol payload limit.
pub fn ensure_snapshot_bound(map: &WireMap) -> Result<()> {
    let size = map
        .iter()
        .map(|(key, value)| key.len() + variant_size(value))
        .sum::<usize>();
    if size > MAX_DBUS_SNAPSHOT_BYTES {
        return Err(ConfigError::rate_limited(
            "snapshot exceeds the payload limit".to_string(),
        ));
    }
    Ok(())
}

fn value_kind_from_str(text: &str) -> Result<ValueKind> {
    match text {
        "bool" => Ok(ValueKind::Bool),
        "int" => Ok(ValueKind::Int),
        "float" => Ok(ValueKind::Float),
        "string" => Ok(ValueKind::String),
        "enum" => Ok(ValueKind::Enum),
        "array" => Ok(ValueKind::Array),
        "object" => Ok(ValueKind::Object),
        _ => Err(ConfigError::schema(format!("unknown schema type {text:?}"))),
    }
}

fn optional_number(
    variant: Option<&&Variant<'_>>,
    kind: ValueKind,
    field: &str,
) -> Result<(Option<i64>, Option<f64>)> {
    let Some(variant) = variant else {
        return Ok((None, None));
    };
    match kind {
        ValueKind::Float => Ok((
            None,
            Some(f64::try_from(unwrap_variant(variant)).map_err(wire_error)?),
        )),
        ValueKind::Int => Ok((
            Some(i64::try_from(unwrap_variant(variant)).map_err(wire_error)?),
            None,
        )),
        _ => Err(ConfigError::schema(format!(
            "{field} is not valid for type {}",
            kind.as_str()
        ))),
    }
}

fn key_from_wire(name: &str, fields: &BTreeMap<String, &Variant<'_>>) -> Result<KeyDefinition> {
    let kind = value_kind_from_str(&expect_string(
        fields
            .get("type")
            .copied()
            .ok_or_else(|| ConfigError::schema(format!("key {name:?} has no type")))?,
    )?)?;
    let default_variant = fields
        .get("default")
        .copied()
        .ok_or_else(|| ConfigError::schema(format!("key {name:?} has no default")))?;
    let default = value_from_variant(default_variant)?;
    let writable = fields
        .get("writable")
        .copied()
        .map(expect_bool)
        .transpose()?
        .unwrap_or(true);
    let description = fields
        .get("description")
        .copied()
        .map(expect_string)
        .transpose()?;
    let (min_int, min_float) = optional_number(fields.get("min"), kind, "min")?;
    let (max_int, max_float) = optional_number(fields.get("max"), kind, "max")?;
    let min_length = fields
        .get("min_length")
        .copied()
        .map(expect_usize)
        .transpose()?;
    let max_length = fields
        .get("max_length")
        .copied()
        .map(expect_usize)
        .transpose()?;
    let pattern = fields
        .get("pattern")
        .copied()
        .map(expect_string)
        .transpose()?;
    let values = fields
        .get("values")
        .copied()
        .map(expect_string_array)
        .transpose()?;
    let items = fields
        .get("items")
        .copied()
        .map(expect_string)
        .transpose()?
        .map(|text| value_kind_from_str(&text))
        .transpose()?;
    let max_items = fields
        .get("max_items")
        .copied()
        .map(expect_usize)
        .transpose()?;
    let mut children = BTreeMap::new();
    if let Some(child_variant) = fields.get("keys") {
        for (child_name, child_definition) in wire_map(child_variant)? {
            let child_fields = wire_map(child_definition)?;
            children.insert(
                child_name.clone(),
                key_from_wire(&child_name, &child_fields)?,
            );
        }
    }

    Ok(KeyDefinition {
        kind,
        default,
        writable,
        description,
        constraints: Constraints {
            min_int,
            max_int,
            min_float,
            max_float,
            min_length,
            max_length,
            pattern,
            values,
            items,
            max_items,
        },
        children,
    })
}

/// Decodes the `a{sv}` schema payload used by `Register`.
///
/// The shape mirrors architecture §6.3: `schema_version`, `namespace`, `owner`,
/// `custom`, `keys`, and optional `renames`. Structural validation is completed
/// by the engine after conversion.
pub fn schema_from_wire(fields: &WireMap) -> Result<Schema> {
    let root = fields
        .iter()
        .map(|(key, value)| Ok((key.clone(), value)))
        .collect::<Result<BTreeMap<_, _>>>()?;
    let schema_version = expect_u64(
        root.get("schema_version")
            .copied()
            .ok_or_else(|| ConfigError::schema("schema has no schema_version".to_string()))?,
    )?;
    let namespace =
        Namespace::parse(&expect_string(root.get("namespace").copied().ok_or_else(
            || ConfigError::schema("schema has no namespace".to_string()),
        )?)?)?;
    let owner = crate::registry::ProgramId::parse(&expect_string(
        root.get("owner")
            .copied()
            .ok_or_else(|| ConfigError::schema("schema has no owner".to_string()))?,
    )?)?;
    let custom = root
        .get("custom")
        .copied()
        .map(|value| expect_bool(value))
        .transpose()?
        .unwrap_or(false);
    let mut keys = BTreeMap::new();
    if let Some(keys_variant) = root.get("keys") {
        for (name, definition_variant) in wire_map(keys_variant)? {
            let definition_fields = wire_map(definition_variant)?;
            keys.insert(name.clone(), key_from_wire(&name, &definition_fields)?);
        }
    }
    let mut renames = BTreeMap::new();
    if let Some(renames_variant) = root.get("renames") {
        for (old, new) in wire_map(renames_variant)? {
            renames.insert(
                ConfigPath::parse(&old)?,
                ConfigPath::parse(&expect_string(new)?)?,
            );
        }
    }
    Ok(Schema {
        schema_version,
        namespace,
        owner,
        custom,
        keys,
        renames,
    })
}

fn key_to_wire(key: &KeyDefinition) -> Result<OwnedVariant> {
    let mut fields = WireMap::new();
    fields.insert(
        "type".to_string(),
        owned_variant_from_value(&Value::String(key.kind.as_str().to_string()))?,
    );
    fields.insert(
        "default".to_string(),
        owned_variant_from_value(&key.default)?,
    );
    fields.insert(
        "writable".to_string(),
        OwnedVariant::try_from(Variant::Bool(key.writable)).map_err(wire_error)?,
    );
    if let Some(description) = &key.description {
        fields.insert(
            "description".to_string(),
            owned_variant_from_value(&Value::String(description.clone()))?,
        );
    }
    let constraints = &key.constraints;
    if let Some(value) = constraints.min_int {
        fields.insert(
            "min".to_string(),
            OwnedVariant::try_from(Variant::I64(value)).map_err(wire_error)?,
        );
    }
    if let Some(value) = constraints.min_float {
        fields.insert(
            "min".to_string(),
            OwnedVariant::try_from(Variant::F64(value)).map_err(wire_error)?,
        );
    }
    if let Some(value) = constraints.max_int {
        fields.insert(
            "max".to_string(),
            OwnedVariant::try_from(Variant::I64(value)).map_err(wire_error)?,
        );
    }
    if let Some(value) = constraints.max_float {
        fields.insert(
            "max".to_string(),
            OwnedVariant::try_from(Variant::F64(value)).map_err(wire_error)?,
        );
    }
    for (name, value) in [
        ("min_length", constraints.min_length),
        ("max_length", constraints.max_length),
        ("max_items", constraints.max_items),
    ] {
        if let Some(value) = value {
            fields.insert(
                name.to_string(),
                OwnedVariant::try_from(Variant::U64(value as u64)).map_err(wire_error)?,
            );
        }
    }
    if let Some(pattern) = &constraints.pattern {
        fields.insert(
            "pattern".to_string(),
            owned_variant_from_value(&Value::String(pattern.clone()))?,
        );
    }
    if let Some(values) = &constraints.values {
        let values = values.clone();
        fields.insert(
            "values".to_string(),
            OwnedVariant::try_from(Variant::from(values)).map_err(wire_error)?,
        );
    }
    if let Some(items) = &constraints.items {
        fields.insert(
            "items".to_string(),
            owned_variant_from_value(&Value::String(items.as_str().to_string()))?,
        );
    }
    if !key.children.is_empty() {
        let mut children = WireMap::new();
        for (name, child) in &key.children {
            children.insert(name.clone(), key_to_wire(child)?);
        }
        fields.insert("keys".to_string(), OwnedVariant::from(children));
    }
    Ok(OwnedVariant::from(fields))
}

/// Encodes a schema in the `a{sv}` structure accepted by [`schema_from_wire`].
pub fn schema_to_wire(schema: &Schema) -> Result<WireMap> {
    let mut fields = WireMap::new();
    fields.insert(
        "schema_version".to_string(),
        OwnedVariant::try_from(Variant::U64(schema.schema_version)).map_err(wire_error)?,
    );
    fields.insert(
        "namespace".to_string(),
        owned_variant_from_value(&Value::String(schema.namespace.as_str().to_string()))?,
    );
    fields.insert(
        "owner".to_string(),
        owned_variant_from_value(&Value::String(schema.owner.as_str().to_string()))?,
    );
    fields.insert(
        "custom".to_string(),
        OwnedVariant::try_from(Variant::Bool(schema.custom)).map_err(wire_error)?,
    );
    let mut keys = WireMap::new();
    for (name, definition) in &schema.keys {
        keys.insert(name.clone(), key_to_wire(definition)?);
    }
    fields.insert("keys".to_string(), OwnedVariant::from(keys));
    let mut renames = BTreeMap::new();
    for (old, new) in &schema.renames {
        renames.insert(old.as_str(), new.as_str());
    }
    fields.insert("renames".to_string(), OwnedVariant::from(renames));
    Ok(fields)
}

/// Parses the two supported mutation options from `a{sv}`.
///
/// Unknown options are rejected so a typo cannot be silently ignored.
pub fn mutation_options_from_wire(options: &WireMap) -> Result<crate::engine::MutationOptions> {
    let mut result = crate::engine::MutationOptions::default();
    for (name, value) in options {
        match name.as_str() {
            "expected_revision" => {
                result.expected_revision = Some(expect_u64(value).map_err(|error| {
                    ConfigError::invalid_value(format!("expected_revision: {error}"))
                })?);
            }
            "wait_durable" => {
                result.wait_durable = expect_bool(value).map_err(|error| {
                    ConfigError::invalid_value(format!("wait_durable: {error}"))
                })?;
            }
            other => {
                return Err(ConfigError::invalid_value(format!(
                    "unknown mutation option {other:?}"
                )));
            }
        }
    }
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::schema::Constraints;
    use std::collections::BTreeMap;

    fn panel_schema() -> Schema {
        Schema {
            schema_version: 2,
            namespace: Namespace::parse("config.panel").unwrap(),
            owner: crate::registry::ProgramId::parse("org.theos.panel").unwrap(),
            custom: true,
            keys: BTreeMap::from([(
                "height".to_string(),
                KeyDefinition {
                    kind: ValueKind::Int,
                    default: Value::Integer(32),
                    writable: true,
                    description: Some("Panel height".to_string()),
                    constraints: Constraints {
                        min_int: Some(16),
                        max_int: Some(128),
                        ..Constraints::default()
                    },
                    children: BTreeMap::new(),
                },
            )]),
            renames: BTreeMap::new(),
        }
    }

    #[test]
    fn values_round_trip_through_native_variants() {
        let object = Value::Object(BTreeMap::from([
            ("enabled".to_string(), Value::Bool(true)),
            (
                "docks".to_string(),
                Value::Array(vec![Value::String("left".to_string()), Value::Integer(2)]),
            ),
        ]));
        let wire = owned_variant_from_value(&object).unwrap();
        assert_eq!(value_from_variant(&wire).unwrap(), object);
    }

    #[test]
    fn schemas_round_trip_through_a_sv() {
        let schema = panel_schema();
        let wire = schema_to_wire(&schema).unwrap();
        let decoded = schema_from_wire(&wire).unwrap();
        assert_eq!(decoded, schema);
        assert!(decoded.validate().is_ok());
    }

    #[test]
    fn oversized_payloads_are_rejected_before_conversion() {
        let text = "x".repeat(MAX_DBUS_REQUEST_BYTES + 1);
        let value = Variant::new(text.as_str());
        let error = ensure_request_bound("Set", &value).unwrap_err();
        assert_eq!(error.code, ErrorCode::RateLimited);
    }

    #[test]
    fn oversized_snapshot_filters_are_rejected() {
        let names = vec!["x".repeat(MAX_DBUS_REQUEST_BYTES)];
        let error = ensure_namespace_filter_bound("snapshot namespaces", &names).unwrap_err();
        assert_eq!(error.code, ErrorCode::RateLimited);
        assert!(ensure_namespace_filter_bound("snapshot namespaces", &[]).is_ok());
    }

    #[test]
    fn unknown_mutation_options_are_rejected() {
        let options = WireMap::from([(
            "typo".to_string(),
            OwnedVariant::try_from(Variant::Bool(true)).unwrap(),
        )]);
        let error = mutation_options_from_wire(&options).unwrap_err();
        assert_eq!(error.code, ErrorCode::InvalidValue);
    }

    fn owned(variant: Variant<'_>) -> OwnedVariant {
        OwnedVariant::try_from(variant).expect("variant converts")
    }

    #[test]
    fn session_errors_expose_stable_codes() {
        let errors = [
            SessionError::InvalidConfig("x".to_string()),
            SessionError::SchemaValidationFailed("x".to_string()),
            SessionError::UnknownKey("x".to_string()),
            SessionError::ReadOnlyKey("x".to_string()),
            SessionError::InvalidValue("x".to_string()),
            SessionError::RevisionConflict("x".to_string()),
            SessionError::PersistenceFailed("x".to_string()),
            SessionError::ReloadFailed("x".to_string()),
            SessionError::RateLimited("x".to_string()),
            SessionError::UnsupportedProtocol("x".to_string()),
            SessionError::NamespaceConflict("x".to_string()),
        ];
        let codes: Vec<_> = errors.iter().map(SessionError::code).collect();
        assert_eq!(
            codes,
            [
                "INVALID_CONFIG",
                "SCHEMA_VALIDATION_FAILED",
                "UNKNOWN_KEY",
                "READ_ONLY_KEY",
                "INVALID_VALUE",
                "REVISION_CONFLICT",
                "PERSISTENCE_FAILED",
                "RELOAD_FAILED",
                "RATE_LIMITED",
                "UNSUPPORTED_PROTOCOL",
                "NAMESPACE_CONFLICT",
            ]
        );
        assert_eq!(
            SessionError::ZBus(zbus::Error::Failure("x".into())).code(),
            "ZBUS"
        );
    }

    #[test]
    fn variant_conversion_covers_widths_and_rejections() {
        for variant in [
            Variant::I16(-1),
            Variant::U16(1),
            Variant::I32(-2),
            Variant::U32(2),
            Variant::I64(-3),
            Variant::U64(3),
            Variant::F64(1.5),
            Variant::Str("text".into()),
        ] {
            assert!(value_from_variant(&variant).is_ok());
        }
        assert_eq!(
            value_from_variant(&Variant::U64(u64::MAX))
                .unwrap_err()
                .code,
            ErrorCode::InvalidValue
        );
        assert_eq!(
            value_from_variant(&Variant::F64(f64::NAN))
                .unwrap_err()
                .code,
            ErrorCode::InvalidValue
        );
        assert!(value_from_variant(&Variant::ObjectPath("/x".try_into().unwrap())).is_err());

        let array = Variant::from(vec![owned(Variant::Bool(true))]);
        assert_eq!(
            value_from_variant(&array).unwrap(),
            Value::Array(vec![Value::Bool(true)])
        );
        let dict = Variant::from(BTreeMap::from([(
            "key".to_string(),
            owned(Variant::Bool(true)),
        )]));
        assert_eq!(
            value_from_variant(&dict).unwrap(),
            Value::Object(BTreeMap::from([("key".to_string(), Value::Bool(true))]))
        );

        let huge_array = Variant::from(vec![
            owned(Variant::Bool(true));
            MAX_DBUS_COLLECTION_ITEMS + 1
        ]);
        assert!(value_from_variant(&huge_array).is_err());
        let huge_dict = Variant::from(
            (0..=MAX_DBUS_COLLECTION_ITEMS)
                .map(|index| (index.to_string(), owned(Variant::Bool(true))))
                .collect::<BTreeMap<_, _>>(),
        );
        assert!(value_from_variant(&huge_dict).is_err());

        let mut deep = owned(Variant::Bool(true));
        for _ in 0..=MAX_CUSTOM_VALUE_DEPTH {
            deep = owned(Variant::from(vec![deep]));
        }
        assert!(value_from_variant(&deep).is_err());
    }

    #[test]
    fn wire_bounds_and_config_maps_are_checked() {
        let map = crate::layer::ConfigMap::from_entries([(
            ConfigPath::parse("config.panel.height").unwrap(),
            Value::Integer(48),
        )]);
        let wire = config_map_to_wire(&map).unwrap();
        assert_eq!(wire.len(), 1);
        assert!(ensure_wire_map_bound("Set", &wire).is_ok());
        assert!(ensure_snapshot_bound(&wire).is_ok());

        let huge = WireMap::from([(
            "x".repeat(MAX_DBUS_REQUEST_BYTES),
            owned(Variant::Bool(true)),
        )]);
        assert!(ensure_wire_map_bound("Set", &huge).is_err());
        let huge_snapshot = WireMap::from([(
            "x".repeat(MAX_DBUS_SNAPSHOT_BYTES),
            owned(Variant::Bool(true)),
        )]);
        assert!(ensure_snapshot_bound(&huge_snapshot).is_err());

        let array = Value::Array(vec![Value::Bool(true); MAX_DBUS_COLLECTION_ITEMS + 1]);
        assert!(owned_variant_from_value(&array).is_err());
        let object = Value::Object(
            (0..=MAX_DBUS_COLLECTION_ITEMS)
                .map(|index| (index.to_string(), Value::Bool(true)))
                .collect(),
        );
        assert!(owned_variant_from_value(&object).is_err());
    }

    #[test]
    fn schema_wire_decoding_covers_optional_fields_and_errors() {
        let mut schema = panel_schema();
        schema.keys.insert(
            "scale".to_string(),
            KeyDefinition {
                kind: ValueKind::Float,
                default: Value::Float(1.0),
                writable: true,
                description: None,
                constraints: Constraints {
                    min_float: Some(0.5),
                    max_float: Some(2.5),
                    ..Constraints::default()
                },
                children: BTreeMap::new(),
            },
        );
        let key = schema.keys.get_mut("height").unwrap();
        key.constraints.min_length = Some(1);
        key.constraints.max_length = Some(8);
        key.constraints.pattern = Some("^[a-z]+$".to_string());
        key.constraints.values = Some(vec!["low".to_string()]);
        key.constraints.items = Some(ValueKind::Int);
        key.constraints.max_items = Some(4);
        key.children.insert(
            "child".to_string(),
            KeyDefinition::new(ValueKind::Int, Value::Integer(1)),
        );
        schema.renames.insert(
            ConfigPath::parse("config.panel.old").unwrap(),
            ConfigPath::parse("config.panel.new").unwrap(),
        );
        let wire = schema_to_wire(&schema).unwrap();
        assert_eq!(schema_from_wire(&wire).unwrap(), schema);

        let mut missing = WireMap::new();
        missing.insert("schema_version".to_string(), owned(Variant::U64(1)));
        assert!(schema_from_wire(&missing).is_err());
        missing.insert(
            "namespace".to_string(),
            owned(Variant::from("config.panel")),
        );
        assert!(schema_from_wire(&missing).is_err());
        missing.insert("owner".to_string(), owned(Variant::from("org.theos.panel")));
        assert!(schema_from_wire(&missing).is_ok());

        let bad_kind = WireMap::from([(
            "keys".to_string(),
            owned(Variant::from(BTreeMap::from([(
                "bad".to_string(),
                owned(Variant::from(BTreeMap::from([(
                    "type".to_string(),
                    owned(Variant::from("mystery")),
                )]))),
            )]))),
        )]);
        assert!(schema_from_wire(&bad_kind).is_err());

        let bad_min = WireMap::from([("min".to_string(), owned(Variant::from("not a number")))]);
        let bad_min_refs = bad_min
            .iter()
            .map(|(key, value)| (key.clone(), &**value))
            .collect::<BTreeMap<_, _>>();
        assert_eq!(
            optional_number(bad_min_refs.get("min"), ValueKind::Int, "min")
                .unwrap_err()
                .code,
            ErrorCode::InvalidValue
        );
        assert_eq!(
            optional_number(bad_min_refs.get("min"), ValueKind::Bool, "min")
                .unwrap_err()
                .code,
            ErrorCode::SchemaValidationFailed
        );
    }

    #[test]
    fn mutation_options_accept_both_supported_fields() {
        let options = WireMap::from([
            ("expected_revision".to_string(), owned(Variant::U64(7))),
            ("wait_durable".to_string(), owned(Variant::Bool(true))),
        ]);
        let parsed = mutation_options_from_wire(&options).unwrap();
        assert_eq!(parsed.expected_revision, Some(7));
        assert!(parsed.wait_durable);

        let bad = WireMap::from([("wait_durable".to_string(), owned(Variant::from("yes")))]);
        assert_eq!(
            mutation_options_from_wire(&bad).unwrap_err().code,
            ErrorCode::InvalidValue
        );
    }
}
