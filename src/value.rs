//! Bounded configuration value types.
//!
//! The engine uses native Rust values that map directly to the native D-Bus
//! types in architecture §5.3. Null is intentionally absent: the architecture
//! represents null as an absent key.

use std::collections::BTreeMap;

/// One configuration value.
///
/// Objects and arrays are atomic leaves at the D-Bus mutation boundary, while
/// nested objects in a schema are exposed as dotted leaf paths inside the engine.
#[derive(Clone, Debug, PartialEq)]
pub enum Value {
    Bool(bool),
    Integer(i64),
    Float(f64),
    String(String),
    Array(Vec<Value>),
    Object(BTreeMap<String, Value>),
}

impl Value {
    /// Returns the schema type name used by validation and error messages.
    pub fn type_name(&self) -> &'static str {
        match self {
            Self::Bool(_) => "bool",
            Self::Integer(_) => "int",
            Self::Float(_) => "float",
            Self::String(_) => "string",
            Self::Array(_) => "array",
            Self::Object(_) => "object",
        }
    }

    /// Returns the nesting depth, where scalar values have depth one.
    pub fn depth(&self) -> usize {
        match self {
            Self::Array(items) => 1 + items.iter().map(Self::depth).max().unwrap_or(0),
            Self::Object(fields) => 1 + fields.values().map(Self::depth).max().unwrap_or(0),
            _ => 1,
        }
    }

    /// Returns a deterministic approximation of the in-memory payload size.
    ///
    /// The estimate is used only for bounded custom values. It counts string
    /// bytes plus fixed per-value overhead and is deliberately conservative.
    pub fn approximate_size(&self) -> usize {
        match self {
            Self::Bool(_) | Self::Integer(_) | Self::Float(_) => 16,
            Self::String(text) => 16 + text.len(),
            Self::Array(items) => 16 + items.iter().map(Self::approximate_size).sum::<usize>(),
            Self::Object(fields) => {
                16 + fields
                    .iter()
                    .map(|(key, value)| key.len() + value.approximate_size())
                    .sum::<usize>()
            }
        }
    }

    /// Returns whether a floating-point value is suitable for configuration.
    ///
    /// NaN and infinities are rejected so equality and no-op detection remain
    /// deterministic.
    pub fn is_finite_number(&self) -> bool {
        match self {
            Self::Float(number) => number.is_finite(),
            Self::Integer(_) => true,
            _ => false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::limits::MAX_CUSTOM_VALUE_BYTES;

    #[test]
    fn value_types_are_bounded_and_typed() {
        let scalar = Value::Integer(32);
        assert_eq!(scalar.type_name(), "int");
        assert_eq!(scalar.depth(), 1);

        let nested = Value::Object(BTreeMap::from([(
            "panel".to_string(),
            Value::Array(vec![Value::String("left".to_string())]),
        )]));
        assert_eq!(nested.type_name(), "object");
        assert_eq!(nested.depth(), 3);
        assert!(nested.approximate_size() < MAX_CUSTOM_VALUE_BYTES);

        assert_eq!(Value::Float(1.5).type_name(), "float");
        assert!(!Value::Float(f64::NAN).is_finite_number());
        assert!(!Value::Float(f64::INFINITY).is_finite_number());
        assert!(Value::Float(1.5).is_finite_number());
        assert!(Value::Integer(1).is_finite_number());
        assert!(!Value::Bool(true).is_finite_number());
    }
}
