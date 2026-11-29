//! Configuration layers and deterministic merging.
//!
//! Layers are stored as flat maps of dotted leaf paths. The YAML loader uses
//! `ConfigMap::from_nested` to flatten user files; a future D-Bus adapter can
//! nest the flat map again without changing engine behavior.

use std::collections::BTreeMap;

use crate::error::{ConfigError, Result};
use crate::limits::MAX_USER_FILE_DEPTH;
use crate::path::ConfigPath;
use crate::value::Value;

/// A flat map of dotted paths to atomic leaf values.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ConfigMap {
    values: BTreeMap<String, Value>,
}

impl ConfigMap {
    /// Creates an empty map.
    pub fn new() -> Self {
        Self::default()
    }

    /// Creates a map from already validated flat entries.
    pub fn from_entries(entries: impl IntoIterator<Item = (ConfigPath, Value)>) -> Self {
        let mut values = BTreeMap::new();
        for (path, value) in entries {
            values.insert(path.as_str(), value);
        }
        Self { values }
    }

    /// Flattens a nested configuration object into dotted leaf paths.
    pub fn from_nested(root: &Value) -> Result<Self> {
        let mut values = BTreeMap::new();
        let Value::Object(fields) = root else {
            return Err(ConfigError::invalid_config(
                "configuration root must be an object".to_string(),
            ));
        };
        for (key, value) in fields {
            flatten(key, value, 1, &mut values)?;
        }
        Ok(Self { values })
    }

    /// Inserts or replaces one leaf value.
    pub fn insert(&mut self, path: &ConfigPath, value: Value) {
        self.values.insert(path.as_str(), value);
    }

    /// Returns one leaf value.
    pub fn get(&self, path: &ConfigPath) -> Option<&Value> {
        self.values.get(&path.as_str())
    }

    /// Removes one leaf value.
    pub fn remove(&mut self, path: &ConfigPath) -> Option<Value> {
        self.values.remove(&path.as_str())
    }

    /// Returns true when the map contains a path.
    pub fn contains(&self, path: &ConfigPath) -> bool {
        self.values.contains_key(&path.as_str())
    }

    /// Iterates over all entries in deterministic path order.
    pub fn iter(&self) -> impl Iterator<Item = (&String, &Value)> {
        self.values.iter()
    }

    /// Returns the number of leaf values.
    pub fn len(&self) -> usize {
        self.values.len()
    }

    /// Returns true when no values are present.
    pub fn is_empty(&self) -> bool {
        self.values.is_empty()
    }

    /// Returns a new map containing paths whose values differ from `other`.
    pub fn diff(&self, other: &ConfigMap) -> Self {
        let mut values = BTreeMap::new();
        for (path, value) in &self.values {
            if other.values.get(path) != Some(value) {
                values.insert(path.clone(), value.clone());
            }
        }
        for (path, value) in &other.values {
            if !self.values.contains_key(path) {
                values.insert(path.clone(), value.clone());
            }
        }
        Self { values }
    }

    /// Overlays `higher` on top of `self` without mutating either input.
    pub fn overlay(&self, higher: &ConfigMap) -> Self {
        let mut values = self.values.clone();
        values.extend(higher.values.clone());
        Self { values }
    }

    /// Returns a map containing only paths in one namespace.
    pub fn in_namespace(&self, namespace: &crate::path::Namespace) -> Result<Self> {
        let mut values = BTreeMap::new();
        for (path, value) in &self.values {
            if ConfigPath::parse(path)?.namespace()? == *namespace {
                values.insert(path.clone(), value.clone());
            }
        }
        Ok(Self { values })
    }

    /// Removes every path in one namespace.
    pub fn remove_namespace(&mut self, namespace: &crate::path::Namespace) -> Result<()> {
        let mut remove = Vec::new();
        for path in self.values.keys() {
            if ConfigPath::parse(path)?.namespace()? == *namespace {
                remove.push(path.clone());
            }
        }
        for path in remove {
            self.values.remove(&path);
        }
        Ok(())
    }
}

/// Values available to `GetLayers` for one path.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct LayerValues {
    pub default: Option<Value>,
    pub user: Option<Value>,
    pub override_value: Option<Value>,
}

/// The three configuration layers in architecture §5.1.
#[derive(Clone, Debug, Default)]
pub struct Layers {
    defaults: ConfigMap,
    user: ConfigMap,
    overrides: ConfigMap,
}

impl Layers {
    /// Creates layers from explicit maps.
    pub fn new(defaults: ConfigMap, user: ConfigMap, overrides: ConfigMap) -> Self {
        Self {
            defaults,
            user,
            overrides,
        }
    }

    /// Returns the effective `defaults < user < overrides` merge.
    pub fn effective(&self) -> ConfigMap {
        self.defaults.overlay(&self.user).overlay(&self.overrides)
    }

    /// Returns a value from the effective configuration.
    pub fn effective_value(&self, path: &ConfigPath) -> Option<&Value> {
        self.overrides
            .get(path)
            .or_else(|| self.user.get(path))
            .or_else(|| self.defaults.get(path))
    }

    /// Returns values from all three layers for one path.
    pub fn values_for(&self, path: &ConfigPath) -> LayerValues {
        LayerValues {
            default: self.defaults.get(path).cloned(),
            user: self.user.get(path).cloned(),
            override_value: self.overrides.get(path).cloned(),
        }
    }

    /// Returns the lower layers used to decide whether an override is minimal.
    pub fn lower_value(&self, path: &ConfigPath) -> Option<&Value> {
        self.user.get(path).or_else(|| self.defaults.get(path))
    }

    /// Returns paths where an override hides a user value.
    pub fn shadowed_paths(&self) -> Vec<ConfigPath> {
        self.overrides
            .iter()
            .filter_map(|(path, _)| {
                let path = ConfigPath::parse(path).ok()?;
                self.user.get(&path).map(|_| path)
            })
            .collect()
    }

    /// Returns the defaults layer.
    pub fn defaults(&self) -> &ConfigMap {
        &self.defaults
    }

    /// Returns the user layer.
    pub fn user(&self) -> &ConfigMap {
        &self.user
    }

    /// Returns the overrides layer.
    pub fn overrides(&self) -> &ConfigMap {
        &self.overrides
    }

    /// Returns mutable access to the defaults layer for schema registration.
    pub fn defaults_mut(&mut self) -> &mut ConfigMap {
        &mut self.defaults
    }

    /// Replaces the user layer.
    pub fn set_user(&mut self, user: ConfigMap) {
        self.user = user;
    }

    /// Replaces the overrides layer.
    pub fn set_overrides(&mut self, overrides: ConfigMap) {
        self.overrides = overrides;
    }
}

fn flatten(
    prefix: &str,
    value: &Value,
    depth: usize,
    values: &mut BTreeMap<String, Value>,
) -> Result<()> {
    if depth > MAX_USER_FILE_DEPTH {
        return Err(ConfigError::invalid_config(format!(
            "configuration depth exceeds {MAX_USER_FILE_DEPTH}"
        )));
    }
    match value {
        Value::Object(fields) if !fields.is_empty() => {
            for (key, child) in fields {
                let next = format!("{prefix}.{key}");
                let _ = ConfigPath::parse(&next)?;
                flatten(&next, child, depth + 1, values)?;
            }
            Ok(())
        }
        _ => {
            let path = ConfigPath::parse(prefix)?;
            if value.depth() > MAX_USER_FILE_DEPTH.saturating_sub(depth + 1).max(1) {
                return Err(ConfigError::invalid_config(
                    "value nesting exceeds configured depth".to_string(),
                ));
            }
            values.insert(path.as_str(), value.clone());
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::path::Namespace;
    use std::collections::BTreeMap;

    #[test]
    fn layer_overlay_respects_precedence() {
        let path = ConfigPath::parse("config.panel.height").unwrap();
        let defaults = ConfigMap::from_entries([(path.clone(), Value::Integer(32))]);
        let user = ConfigMap::from_entries([(path.clone(), Value::Integer(40))]);
        let overrides = ConfigMap::from_entries([(path.clone(), Value::Integer(48))]);
        let layers = Layers::new(defaults, user, overrides);

        assert_eq!(layers.effective_value(&path), Some(&Value::Integer(48)));
        assert_eq!(
            layers.values_for(&path),
            LayerValues {
                default: Some(Value::Integer(32)),
                user: Some(Value::Integer(40)),
                override_value: Some(Value::Integer(48)),
            }
        );
        assert_eq!(layers.shadowed_paths(), vec![path]);
    }

    #[test]
    fn nested_config_flattens_to_leaf_paths() {
        let root = Value::Object(BTreeMap::from([(
            "config".to_string(),
            Value::Object(BTreeMap::from([(
                "panel".to_string(),
                Value::Object(BTreeMap::from([("height".to_string(), Value::Integer(40))])),
            )])),
        )]));
        let map = ConfigMap::from_nested(&root).unwrap();
        assert_eq!(
            map.get(&ConfigPath::parse("config.panel.height").unwrap()),
            Some(&Value::Integer(40))
        );
        let namespace = Namespace::parse("config.panel").unwrap();
        assert_eq!(map.in_namespace(&namespace).unwrap().len(), 1);
    }

    #[test]
    fn nested_config_enforces_root_and_depth_limits() {
        assert!(ConfigMap::new().is_empty());
        assert!(ConfigMap::from_nested(&Value::Bool(true)).is_err());

        let mut deep_object = Value::Bool(true);
        for _ in 0..=MAX_USER_FILE_DEPTH {
            deep_object = Value::Object(BTreeMap::from([("a".to_string(), deep_object)]));
        }
        let root = Value::Object(BTreeMap::from([("a".to_string(), deep_object)]));
        assert!(ConfigMap::from_nested(&root).is_err());

        let mut deep_value = Value::Bool(true);
        for _ in 0..MAX_USER_FILE_DEPTH {
            deep_value = Value::Array(vec![deep_value]);
        }
        let root = Value::Object(BTreeMap::from([("a".to_string(), deep_value)]));
        assert!(ConfigMap::from_nested(&root).is_err());
    }
}
