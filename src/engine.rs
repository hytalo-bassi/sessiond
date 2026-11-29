//! In-process configuration engine.
//!
//! This module owns the effective configuration, schema registry, overrides,
//! and revision chains. It has no D-Bus, filesystem, or timer dependency; all
//! behavior can be exercised directly from tests.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::error::{ConfigError, Result};
use crate::layer::{ConfigMap, LayerValues, Layers};
use crate::limits::{MAX_CUSTOM_KEYS_PER_NAMESPACE, MAX_OVERRIDES_FILE_BYTES, MAX_USER_FILE_BYTES};
use crate::path::{ConfigPath, Namespace};
use crate::registry::{
    NamespaceInfo, NamespaceStatus, ProgramId, RegisterEffect, Registry, SchemaOrigin,
};
use crate::revision::RevisionState;
use crate::schema::{Schema, ValidatedSchema};
use crate::value::Value;

/// Origin recorded in a change signal.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChangeOrigin {
    Set,
    Reset,
    Reload,
    Schema,
    System,
}

impl ChangeOrigin {
    /// Returns the stable origin name used by clients.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Set => "set",
            Self::Reset => "reset",
            Self::Reload => "reload",
            Self::Schema => "schema",
            Self::System => "system",
        }
    }
}

/// Options that apply to a mutation.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MutationOptions {
    /// If present, must equal the last-changed revision of every affected namespace.
    pub expected_revision: Option<u64>,
    /// When true, the caller waits for persistence before accepting the mutation.
    ///
    /// The in-process store implements this by flushing immediately. Without a
    /// store, the setting is ignored.
    pub wait_durable: bool,
}

/// Observable equivalent of a future `ConfigChanged` signal.
#[derive(Clone, Debug, PartialEq)]
pub struct ConfigChangedEvent {
    pub namespace: Namespace,
    pub instance_id: String,
    pub from_revision: u64,
    pub to_revision: u64,
    pub origin: ChangeOrigin,
    pub changes: ConfigMap,
    pub removed: Vec<ConfigPath>,
}

/// Result of a mutation.
#[derive(Clone, Debug, PartialEq)]
pub struct MutationResult {
    pub revision: u64,
    /// True only when a persistence store has confirmed the revision on disk.
    pub durable: bool,
    pub events: Vec<ConfigChangedEvent>,
}

/// Result of registering a schema.
#[derive(Clone, Debug, PartialEq)]
pub struct RegistrationResult {
    /// `None` means the registration was a no-op.
    pub revision: Option<u64>,
    /// True only when a persistence store has confirmed the revision on disk.
    pub durable: bool,
    pub events: Vec<ConfigChangedEvent>,
    pub dropped_paths: Vec<ConfigPath>,
}

/// The canonical in-memory configuration authority.
#[derive(Clone, Debug)]
pub struct Engine {
    registry: Registry,
    layers: Layers,
    revisions: RevisionState,
    instance_id: String,
}

impl Engine {
    /// Creates an empty engine with a fresh instance ID.
    pub fn new() -> Self {
        Self {
            registry: Registry::new(),
            layers: Layers::default(),
            revisions: RevisionState::new(),
            instance_id: new_instance_id(),
        }
    }

    /// Returns the daemon-lifetime instance ID.
    pub fn instance_id(&self) -> &str {
        &self.instance_id
    }

    /// Returns the current global revision.
    pub fn revision(&self) -> u64 {
        self.revisions.global()
    }

    /// Returns the last-changed revision of a namespace.
    ///
    /// `meta` has no schema commits of its own, so it uses the global revision.
    pub fn namespace_revision(&self, namespace: &Namespace) -> u64 {
        if namespace.is_meta() {
            self.revisions.global()
        } else {
            self.revisions.last_changed(namespace)
        }
    }

    /// Returns namespace lifecycle status.
    pub fn status(&self, namespace: &Namespace) -> NamespaceStatus {
        self.registry.status(namespace)
    }

    /// Returns deterministic metadata for loaded namespaces.
    pub fn namespace_info(&self) -> Vec<NamespaceInfo> {
        self.registry.namespace_info()
    }

    /// Returns the read-only registry view.
    pub fn registry(&self) -> &Registry {
        &self.registry
    }

    /// Returns namespaces that have stored values but no valid schema.
    ///
    /// Dormant values are preserved verbatim and are not served as effective
    /// configuration, but clients still need to discover the namespaces in
    /// `meta.namespaces`.
    pub fn dormant_namespaces(&self) -> Vec<Namespace> {
        let mut namespaces = BTreeSet::new();
        for layer in [self.layers.user(), self.layers.overrides()] {
            for (path, _) in layer.iter() {
                let Ok(path) = ConfigPath::parse(path) else {
                    continue;
                };
                let Ok(namespace) = path.namespace() else {
                    continue;
                };
                if self.registry.status(&namespace) == NamespaceStatus::Dormant {
                    namespaces.insert(namespace);
                }
            }
        }
        namespaces.into_iter().collect()
    }

    /// Returns one effective value, or `None` for dormant namespaces.
    pub fn get(&self, path: &ConfigPath) -> Option<&Value> {
        let namespace = path.namespace().ok()?;
        if !self.is_served(&namespace) {
            return None;
        }
        self.layers.effective_value(path)
    }

    /// Returns the effective snapshot for all served namespaces.
    pub fn snapshot(&self) -> ConfigMap {
        let effective = self.layers.effective();
        let mut entries = Vec::new();
        for (path_text, value) in effective.iter() {
            let Ok(path) = ConfigPath::parse(path_text) else {
                continue;
            };
            let Ok(namespace) = path.namespace() else {
                continue;
            };
            if self.is_served(&namespace) {
                entries.push((path, value.clone()));
            }
        }
        ConfigMap::from_entries(entries)
    }

    /// Returns the current overrides layer for deterministic persistence.
    pub fn overrides_layer(&self) -> &ConfigMap {
        self.layers.overrides()
    }

    /// Returns all three layer values for a path.
    pub fn layers_for(&self, path: &ConfigPath) -> LayerValues {
        self.layers.values_for(path)
    }

    /// Returns paths hidden by overrides.
    pub fn shadowed_paths(&self) -> Vec<ConfigPath> {
        self.layers.shadowed_paths()
    }

    /// Replaces the user layer after strict validation.
    ///
    /// Invalid user content is rejected as a whole. Dormant namespace values
    /// are preserved without validation.
    pub fn replace_user_layer(&mut self, user: ConfigMap) -> Result<()> {
        let (normalized, _) = self.normalize_layer(&user, true)?;
        if layer_size(&normalized) > MAX_USER_FILE_BYTES {
            return Err(ConfigError::invalid_config(
                "user layer exceeds file size limit".to_string(),
            ));
        }
        self.validate_custom_counts(&normalized, self.layers.overrides())?;
        self.layers.set_user(normalized);
        Ok(())
    }

    /// Replaces the user layer and commits any effective change in one revision.
    ///
    /// Used by reload paths. A validation failure leaves the active layer and
    /// revision untouched.
    pub fn replace_user_layer_with_events(
        &mut self,
        user: ConfigMap,
        origin: ChangeOrigin,
    ) -> Result<MutationResult> {
        let before = self.snapshot();
        self.replace_user_layer(user)?;
        Ok(self.commit_changes(&before, &[], origin))
    }

    /// Adopts a fully validated candidate state in one commit.
    ///
    /// The candidate is prepared by cloning this engine and applying all staged
    /// changes to the clone. Its revision counter is intentionally discarded;
    /// this engine creates one new revision for the whole batch. The instance
    /// ID is preserved because this is the same daemon lifetime.
    pub fn replace_candidate_and_commit(
        &mut self,
        candidate: Engine,
        removed: &[ConfigPath],
        origin: ChangeOrigin,
    ) -> MutationResult {
        let before = self.snapshot();
        self.registry = candidate.registry;
        self.layers = candidate.layers;
        self.commit_changes(&before, removed, origin)
    }

    /// Replaces the overrides layer, dropping invalid entries individually.
    pub fn replace_overrides_layer(&mut self, overrides: ConfigMap) -> Result<Vec<ConfigPath>> {
        let (normalized, dropped) = self.normalize_layer(&overrides, false)?;
        if layer_size(&normalized) > MAX_OVERRIDES_FILE_BYTES {
            return Err(ConfigError::invalid_config(
                "overrides layer exceeds file size limit".to_string(),
            ));
        }
        self.validate_custom_counts(self.layers.user(), &normalized)?;
        self.layers.set_overrides(normalized);
        Ok(dropped)
    }

    /// Registers a schema and applies rename/default migrations in one commit.
    pub fn register_schema(
        &mut self,
        program_id: &ProgramId,
        schema: Schema,
        origin: SchemaOrigin,
        live: bool,
    ) -> Result<RegistrationResult> {
        let namespace = schema.namespace.clone();
        let before = self.snapshot();
        let old_schema = self.registry.schema(&namespace).cloned();
        let effect = self.registry.register(program_id, schema, origin, live)?;
        if effect == RegisterEffect::Identical {
            return Ok(RegistrationResult {
                revision: None,
                durable: false,
                events: Vec::new(),
                dropped_paths: Vec::new(),
            });
        }

        let new_schema = self
            .registry
            .schema(&namespace)
            .cloned()
            .ok_or_else(|| ConfigError::schema("registered schema disappeared".to_string()))?;
        self.replace_defaults(&namespace, &new_schema)?;

        let (user, mut dropped) = self.migrate_layer(
            self.layers.user(),
            &namespace,
            old_schema.as_ref(),
            &new_schema,
        )?;
        let (overrides, override_dropped) = self.migrate_layer(
            self.layers.overrides(),
            &namespace,
            old_schema.as_ref(),
            &new_schema,
        )?;
        dropped.extend(override_dropped);
        self.layers.set_user(user);
        self.layers.set_overrides(overrides);
        self.validate_custom_counts(self.layers.user(), self.layers.overrides())?;

        let mutation = self.commit_changes(&before, &dropped, ChangeOrigin::Schema);
        let revision = if mutation.events.is_empty() {
            None
        } else {
            Some(mutation.revision)
        };
        Ok(RegistrationResult {
            revision,
            durable: false,
            events: mutation.events,
            dropped_paths: dropped,
        })
    }

    /// Updates program presence without changing configuration or revisions.
    pub fn set_program_presence(&mut self, program_id: &ProgramId, live: bool) -> Vec<Namespace> {
        self.registry.set_presence(program_id, live)
    }

    /// Sets one leaf value.
    pub fn set(
        &mut self,
        path: ConfigPath,
        value: Value,
        options: MutationOptions,
    ) -> Result<MutationResult> {
        let before = self.layers.effective();
        let namespace = path.namespace()?;
        self.ensure_writable_namespace(&namespace, &options)?;
        let schema = self.registry.schema(&namespace).ok_or_else(|| {
            ConfigError::unknown_key(format!("no schema for namespace {}", namespace.as_str()))
        })?;
        let normalized = self.prepare_value(schema, &path, &value)?;

        let mut overrides = self.layers.overrides().clone();
        apply_override_write(&mut overrides, &self.layers, &path, normalized);
        self.validate_custom_counts(self.layers.user(), &overrides)?;
        let candidate_effective = Layers::new(
            self.layers.defaults().clone(),
            self.layers.user().clone(),
            overrides.clone(),
        )
        .effective();
        if candidate_effective == before {
            return Ok(self.no_op());
        }
        self.layers.set_overrides(overrides);
        Ok(self.commit_changes(&before, &[], ChangeOrigin::Set))
    }

    /// Applies a batch of mutations atomically with one revision.
    pub fn set_many(
        &mut self,
        values: BTreeMap<ConfigPath, Value>,
        options: MutationOptions,
    ) -> Result<MutationResult> {
        let before = self.layers.effective();
        let mut namespaces = BTreeSet::new();
        for path in values.keys() {
            namespaces.insert(path.namespace()?);
        }
        for namespace in &namespaces {
            self.ensure_writable_namespace(namespace, &options)?;
        }

        let mut prepared = Vec::with_capacity(values.len());
        for (path, value) in values {
            let namespace = path.namespace()?;
            let schema = self.registry.schema(&namespace).ok_or_else(|| {
                ConfigError::unknown_key(format!("no schema for namespace {}", namespace.as_str()))
            })?;
            let normalized = self.prepare_value(schema, &path, &value)?;
            prepared.push((path, normalized));
        }

        let mut overrides = self.layers.overrides().clone();
        for (path, normalized) in prepared {
            apply_override_write(&mut overrides, &self.layers, &path, normalized);
        }
        self.validate_custom_counts(self.layers.user(), &overrides)?;
        let candidate_effective = Layers::new(
            self.layers.defaults().clone(),
            self.layers.user().clone(),
            overrides.clone(),
        )
        .effective();
        if candidate_effective == before {
            return Ok(self.no_op());
        }
        self.layers.set_overrides(overrides);
        Ok(self.commit_changes(&before, &[], ChangeOrigin::Set))
    }

    /// Removes the override for one path.
    pub fn reset(&mut self, path: ConfigPath, options: MutationOptions) -> Result<MutationResult> {
        let before = self.layers.effective();
        let namespace = path.namespace()?;
        self.ensure_writable_namespace(&namespace, &options)?;
        let schema = self.registry.schema(&namespace).ok_or_else(|| {
            ConfigError::unknown_key(format!("no schema for namespace {}", namespace.as_str()))
        })?;
        let relative = path.relative_key()?;
        let known = schema.definition(&relative).is_some()
            || (schema.custom() && !has_leaf_ancestor(schema, &relative));
        if !known {
            return Err(ConfigError::unknown_key(format!(
                "unknown key {}",
                path.as_str()
            )));
        }
        if !self.layers.overrides().contains(&path) {
            return Ok(self.no_op());
        }

        let mut overrides = self.layers.overrides().clone();
        overrides.remove(&path);
        self.layers.set_overrides(overrides);
        let after = self.layers.effective();
        let removed = if after.get(&path).is_none() {
            vec![path]
        } else {
            Vec::new()
        };
        Ok(self.commit_changes(&before, &removed, ChangeOrigin::Reset))
    }

    fn is_served(&self, namespace: &Namespace) -> bool {
        namespace.is_meta() || self.registry.status(namespace) != NamespaceStatus::Dormant
    }

    fn ensure_writable_namespace(
        &self,
        namespace: &Namespace,
        options: &MutationOptions,
    ) -> Result<()> {
        if namespace.is_meta() {
            return Err(ConfigError::read_only(
                "meta namespace is read-only".to_string(),
            ));
        }
        if self.registry.status(namespace) == NamespaceStatus::Dormant {
            return Err(ConfigError::unknown_key(format!(
                "namespace {} has no valid schema",
                namespace.as_str()
            )));
        }
        if let Some(expected) = options.expected_revision {
            let actual = self.revisions.last_changed(namespace);
            if actual != expected {
                return Err(ConfigError::revision_conflict(format!(
                    "expected revision {expected}, found {actual} for {}",
                    namespace.as_str()
                )));
            }
        }
        Ok(())
    }

    fn prepare_value(
        &self,
        schema: &ValidatedSchema,
        path: &ConfigPath,
        value: &Value,
    ) -> Result<Value> {
        let relative = path.relative_key()?;
        if let Some(definition) = schema.definition(&relative) {
            if !definition.is_leaf() {
                return Err(ConfigError::invalid_value(
                    "writes target leaves, not objects with declared children".to_string(),
                ));
            }
            if !definition.writable {
                return Err(ConfigError::read_only(format!(
                    "key {} is read-only",
                    path.as_str()
                )));
            }
        } else if !schema.custom() {
            return Err(ConfigError::unknown_key(format!(
                "unknown key {}",
                path.as_str()
            )));
        } else if has_leaf_ancestor(schema, &relative) {
            return Err(ConfigError::invalid_value(format!(
                "cannot add custom key below scalar {}",
                path.as_str()
            )));
        }
        schema.normalize_value(&relative, value)
    }

    fn normalize_layer(
        &self,
        layer: &ConfigMap,
        strict: bool,
    ) -> Result<(ConfigMap, Vec<ConfigPath>)> {
        let mut entries = Vec::new();
        let mut dropped = Vec::new();
        for (path_text, value) in layer.iter() {
            let path = ConfigPath::parse(path_text)?;
            let namespace = path.namespace()?;
            if namespace.is_meta() {
                if strict {
                    return Err(ConfigError::read_only(
                        "meta cannot be set through a configuration layer".to_string(),
                    ));
                }
                dropped.push(path);
                continue;
            }
            if self.registry.status(&namespace) == NamespaceStatus::Dormant {
                entries.push((path, value.clone()));
                continue;
            }
            let schema = self.registry.schema(&namespace).ok_or_else(|| {
                ConfigError::invalid_config(format!(
                    "namespace {} is not dormant but has no schema",
                    namespace.as_str()
                ))
            })?;
            let relative = path.relative_key()?;
            match schema.normalize_stored_value(&relative, value) {
                Ok(normalized) => entries.push((path, normalized)),
                Err(error) if strict => return Err(error),
                Err(_) => dropped.push(path),
            }
        }
        Ok((ConfigMap::from_entries(entries), dropped))
    }

    fn validate_custom_counts(&self, user: &ConfigMap, overrides: &ConfigMap) -> Result<()> {
        for info in self.registry.namespace_info() {
            let Some(schema) = self.registry.schema(&info.namespace) else {
                continue;
            };
            if !schema.custom() {
                continue;
            }
            let declared = schema.declared_paths();
            let mut custom = BTreeSet::new();
            for layer in [user, overrides] {
                for (path_text, _) in layer.iter() {
                    let path = ConfigPath::parse(path_text)?;
                    if path.namespace()? != info.namespace {
                        continue;
                    }
                    let relative = path.relative_key()?;
                    if !declared.contains(&relative) {
                        custom.insert(relative);
                    }
                }
            }
            if custom.len() > MAX_CUSTOM_KEYS_PER_NAMESPACE {
                return Err(ConfigError::invalid_value(format!(
                    "custom key limit {MAX_CUSTOM_KEYS_PER_NAMESPACE} exceeded in {}",
                    info.namespace.as_str()
                )));
            }
        }
        Ok(())
    }

    fn replace_defaults(&mut self, namespace: &Namespace, schema: &ValidatedSchema) -> Result<()> {
        self.layers.defaults_mut().remove_namespace(namespace)?;
        for relative in schema.declared_paths() {
            let Some(default) = schema.normalized_default(&relative) else {
                continue;
            };
            let path = ConfigPath::parse(&format!("{}.{}", namespace.as_str(), relative))?;
            self.layers.defaults_mut().insert(&path, default.clone());
        }
        Ok(())
    }

    fn migrate_layer(
        &self,
        layer: &ConfigMap,
        namespace: &Namespace,
        old_schema: Option<&ValidatedSchema>,
        new_schema: &ValidatedSchema,
    ) -> Result<(ConfigMap, Vec<ConfigPath>)> {
        let mut entries = Vec::new();
        let mut dropped = Vec::new();
        for (path_text, value) in layer.iter() {
            let path = ConfigPath::parse(path_text)?;
            if path.namespace()? != *namespace {
                entries.push((path, value.clone()));
                continue;
            }

            let mut target = path.clone();
            let mut migrated = value.clone();
            if let Some(old_schema) = old_schema {
                if let Some(renamed) = new_schema.schema.renames.get(&path) {
                    target = renamed.clone();
                }
                let old_relative = path.relative_key()?;
                if old_schema.normalized_default(&old_relative) == Some(value) {
                    let new_relative = target.relative_key()?;
                    if let Some(new_default) = new_schema.normalized_default(&new_relative) {
                        migrated = new_default.clone();
                    }
                }
            }

            let relative = target.relative_key()?;
            match new_schema.normalize_stored_value(&relative, &migrated) {
                Ok(normalized) => entries.push((target, normalized)),
                Err(_) => dropped.push(target),
            }
        }
        Ok((ConfigMap::from_entries(entries), dropped))
    }

    fn commit_changes(
        &mut self,
        before: &ConfigMap,
        removed: &[ConfigPath],
        origin: ChangeOrigin,
    ) -> MutationResult {
        let Some(result) = self.try_commit_changes(before, removed, origin) else {
            return self.no_op();
        };
        result
    }

    fn try_commit_changes(
        &mut self,
        before: &ConfigMap,
        removed: &[ConfigPath],
        origin: ChangeOrigin,
    ) -> Option<MutationResult> {
        let after = self.snapshot();
        let changes = after.diff(before);
        let removed_set = removed
            .iter()
            .filter(|path| after.get(path).is_none())
            .cloned()
            .collect::<BTreeSet<_>>();
        if changes.is_empty() && removed_set.is_empty() {
            return None;
        }

        let mut namespaces = BTreeSet::new();
        for path_text in changes.iter().map(|(path, _)| path) {
            let path = ConfigPath::parse(path_text).ok()?;
            namespaces.insert(path.namespace().ok()?);
        }
        for path in &removed_set {
            namespaces.insert(path.namespace().ok()?);
        }

        let commit = self
            .revisions
            .begin_commit(&namespaces.iter().cloned().collect::<Vec<_>>());
        let mut events = Vec::with_capacity(namespaces.len());
        for namespace in &namespaces {
            let changes = changes.in_namespace(namespace).ok()?;
            events.push(ConfigChangedEvent {
                namespace: namespace.clone(),
                instance_id: self.instance_id.clone(),
                from_revision: commit.previous.get(namespace).copied().unwrap_or(0),
                to_revision: commit.global,
                origin,
                changes,
                removed: removed_set
                    .iter()
                    .filter(|path| path.namespace().ok().as_ref() == Some(namespace))
                    .cloned()
                    .collect(),
            });
        }
        Some(MutationResult {
            revision: commit.global,
            durable: false,
            events,
        })
    }

    fn no_op(&self) -> MutationResult {
        MutationResult {
            revision: self.revisions.global(),
            durable: false,
            events: Vec::new(),
        }
    }
}

impl Default for Engine {
    fn default() -> Self {
        Self::new()
    }
}

fn apply_override_write(
    overrides: &mut ConfigMap,
    layers: &Layers,
    path: &ConfigPath,
    value: Value,
) {
    if layers.lower_value(path) == Some(&value) {
        overrides.remove(path);
    } else {
        overrides.insert(path, value);
    }
}

fn has_leaf_ancestor(schema: &ValidatedSchema, relative: &str) -> bool {
    let segments = relative.split('.').collect::<Vec<_>>();
    for end in 1..segments.len() {
        let prefix = segments[..end].join(".");
        if schema
            .definition(&prefix)
            .is_some_and(|definition| definition.is_leaf())
        {
            return true;
        }
    }
    false
}

fn layer_size(layer: &ConfigMap) -> usize {
    layer
        .iter()
        .map(|(path, value)| path.len() + value.approximate_size())
        .sum()
}

fn new_instance_id() -> String {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos() as u64;
    let sequence = COUNTER.fetch_add(1, Ordering::Relaxed);
    format!("{:016x}-{:x}-{:x}", nanos, std::process::id(), sequence)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::ErrorCode;
    use crate::limits::{MAX_CUSTOM_KEYS_PER_NAMESPACE, MAX_CUSTOM_VALUE_BYTES};
    use crate::schema::{Constraints, KeyDefinition, ValueKind};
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
                    KeyDefinition {
                        constraints: Constraints {
                            min_int: Some(16),
                            max_int: Some(128),
                            ..Constraints::default()
                        },
                        ..KeyDefinition::new(ValueKind::Int, Value::Integer(32))
                    },
                ),
                (
                    "enabled".to_string(),
                    KeyDefinition::new(ValueKind::Bool, Value::Bool(true)),
                ),
            ]),
            renames: BTreeMap::new(),
        }
    }

    fn custom_schema(owner: &ProgramId) -> Schema {
        Schema {
            owner: owner.clone(),
            custom: true,
            ..panel_schema()
        }
    }

    fn engine_with_panel() -> Engine {
        let mut engine = Engine::new();
        let owner = ProgramId::parse("org.theos.panel").unwrap();
        engine
            .register_schema(&owner, panel_schema(), SchemaOrigin::System, true)
            .expect("panel schema registers");
        engine
    }

    #[test]
    fn set_and_no_op_behavior_are_correct() {
        let mut engine = engine_with_panel();
        let path = ConfigPath::parse("config.panel.height").unwrap();
        assert_eq!(engine.revision(), 1);

        let result = engine
            .set(path.clone(), Value::Integer(48), MutationOptions::default())
            .unwrap();
        assert_eq!(result.revision, 2);
        assert!(!result.durable);
        assert_eq!(result.events.len(), 1);
        assert_eq!(result.events[0].from_revision, 1);
        assert_eq!(result.events[0].to_revision, 2);
        assert_eq!(engine.get(&path), Some(&Value::Integer(48)));

        let no_op = engine
            .set(path.clone(), Value::Integer(48), MutationOptions::default())
            .unwrap();
        assert_eq!(no_op.revision, 2);
        assert!(no_op.events.is_empty());
        assert_eq!(engine.revision(), 2);

        assert!(
            engine
                .set(path.clone(), Value::Integer(8), MutationOptions::default())
                .is_err()
        );
    }

    #[test]
    fn reset_removes_override_and_reports_lower_value() {
        let mut engine = engine_with_panel();
        let user = ConfigMap::from_entries([(
            ConfigPath::parse("config.panel.height").unwrap(),
            Value::Integer(40),
        )]);
        engine.replace_user_layer(user).unwrap();

        let path = ConfigPath::parse("config.panel.height").unwrap();
        engine
            .set(path.clone(), Value::Integer(48), MutationOptions::default())
            .unwrap();
        assert_eq!(
            engine.layers_for(&path).override_value,
            Some(Value::Integer(48))
        );
        assert_eq!(engine.shadowed_paths(), vec![path.clone()]);

        let result = engine
            .reset(path.clone(), MutationOptions::default())
            .unwrap();
        assert_eq!(
            result.events[0].changes.get(&path),
            Some(&Value::Integer(40))
        );
        assert_eq!(engine.get(&path), Some(&Value::Integer(40)));
        assert_eq!(engine.layers_for(&path).override_value, None);

        let no_op = engine
            .reset(path.clone(), MutationOptions::default())
            .unwrap();
        assert!(no_op.events.is_empty());
    }

    #[test]
    fn set_many_is_atomic_and_single_revision() {
        let mut engine = engine_with_panel();
        let owner = ProgramId::parse("org.theos.osd").unwrap();
        engine
            .register_schema(
                &owner,
                Schema {
                    schema_version: 1,
                    namespace: Namespace::parse("config.osd").unwrap(),
                    owner: owner.clone(),
                    custom: false,
                    keys: BTreeMap::from([(
                        "duration".to_string(),
                        KeyDefinition::new(ValueKind::Int, Value::Integer(1200)),
                    )]),
                    renames: BTreeMap::new(),
                },
                SchemaOrigin::System,
                true,
            )
            .unwrap();

        let values = BTreeMap::from([
            (
                ConfigPath::parse("config.panel.height").unwrap(),
                Value::Integer(64),
            ),
            (
                ConfigPath::parse("config.osd.duration").unwrap(),
                Value::Integer(1500),
            ),
        ]);
        let result = engine
            .set_many(values.clone(), MutationOptions::default())
            .unwrap();
        assert_eq!(result.revision, 3);
        assert_eq!(result.events.len(), 2);
        assert!(result.events.iter().all(|event| event.to_revision == 3));

        let invalid = BTreeMap::from([
            (
                ConfigPath::parse("config.panel.height").unwrap(),
                Value::Integer(72),
            ),
            (
                ConfigPath::parse("config.osd.duration").unwrap(),
                Value::String("bad".into()),
            ),
        ]);
        assert!(
            engine
                .set_many(invalid, MutationOptions::default())
                .is_err()
        );
        assert_eq!(
            engine.get(&ConfigPath::parse("config.panel.height").unwrap()),
            Some(&Value::Integer(64))
        );
        assert_eq!(engine.revision(), 3);
    }

    #[test]
    fn dormant_namespace_values_are_not_served_or_writable() {
        let mut engine = Engine::new();
        let path = ConfigPath::parse("extensions.org_theos_note.label").unwrap();
        let user = ConfigMap::from_entries([(path.clone(), Value::String("kept".into()))]);
        engine.replace_user_layer(user).unwrap();

        assert_eq!(
            engine.status(&path.namespace().unwrap()),
            NamespaceStatus::Dormant
        );
        assert_eq!(engine.get(&path), None);
        assert!(
            !engine
                .snapshot()
                .iter()
                .any(|(key, _)| key == &path.as_str())
        );
        assert!(
            engine
                .set(
                    path.clone(),
                    Value::String("new".into()),
                    MutationOptions::default()
                )
                .is_err()
        );

        let owner = ProgramId::parse("org.theos.note").unwrap();
        let schema = Schema {
            schema_version: 1,
            namespace: path.namespace().unwrap(),
            owner: owner.clone(),
            custom: false,
            keys: BTreeMap::from([(
                "label".to_string(),
                KeyDefinition::new(ValueKind::String, Value::String("".into())),
            )]),
            renames: BTreeMap::new(),
        };
        let registered = engine
            .register_schema(&owner, schema, SchemaOrigin::Registered, true)
            .unwrap();
        assert_eq!(registered.revision, Some(1));
        assert_eq!(engine.get(&path), Some(&Value::String("kept".into())));
    }

    #[test]
    fn custom_key_limits_are_enforced() {
        let mut engine = Engine::new();
        let owner = ProgramId::parse("org.theos.notes").unwrap();
        engine
            .register_schema(
                &owner,
                custom_schema(&owner),
                SchemaOrigin::Registered,
                true,
            )
            .unwrap();

        let path = ConfigPath::parse("config.panel.note").unwrap();
        engine
            .set(
                path.clone(),
                Value::String("x".repeat(MAX_CUSTOM_VALUE_BYTES)),
                MutationOptions::default(),
            )
            .unwrap_err();
        assert_eq!(
            engine
                .set(
                    path.clone(),
                    Value::String("ok".into()),
                    MutationOptions::default()
                )
                .unwrap()
                .events
                .len(),
            1
        );
        assert_eq!(engine.get(&path), Some(&Value::String("ok".into())));
    }

    #[test]
    fn expected_revision_conflicts_are_rejected() {
        let mut engine = engine_with_panel();
        let path = ConfigPath::parse("config.panel.height").unwrap();
        engine
            .set(path.clone(), Value::Integer(48), MutationOptions::default())
            .unwrap();
        let options = MutationOptions {
            expected_revision: Some(0),
            wait_durable: false,
        };
        assert!(
            engine
                .set(path.clone(), Value::Integer(64), options)
                .is_err()
        );
        assert_eq!(engine.get(&path), Some(&Value::Integer(48)));
    }

    #[test]
    fn schema_upgrade_migrates_renames_defaults_and_drops_invalid_values() {
        let mut engine = Engine::new();
        let owner = ProgramId::parse("org.theos.panel").unwrap();
        let namespace = Namespace::parse("config.panel").unwrap();
        let v1 = Schema {
            schema_version: 1,
            keys: BTreeMap::from([
                (
                    "old".to_string(),
                    KeyDefinition::new(ValueKind::Int, Value::Integer(1)),
                ),
                (
                    "limit".to_string(),
                    KeyDefinition::new(ValueKind::Int, Value::Integer(0)),
                ),
            ]),
            ..panel_schema()
        };
        engine
            .register_schema(&owner, v1, SchemaOrigin::Registered, true)
            .unwrap();

        engine
            .replace_user_layer(ConfigMap::from_entries([(
                ConfigPath::parse("config.panel.old").unwrap(),
                Value::Integer(1),
            )]))
            .unwrap();
        engine
            .replace_overrides_layer(ConfigMap::from_entries([
                (
                    ConfigPath::parse("config.panel.old").unwrap(),
                    Value::Integer(2),
                ),
                (
                    ConfigPath::parse("config.panel.limit").unwrap(),
                    Value::Integer(9),
                ),
            ]))
            .unwrap();

        let mut v2 = Schema {
            schema_version: 2,
            keys: BTreeMap::from([
                (
                    "new".to_string(),
                    KeyDefinition::new(ValueKind::Int, Value::Integer(7)),
                ),
                (
                    "limit".to_string(),
                    KeyDefinition {
                        constraints: Constraints {
                            max_int: Some(5),
                            ..Constraints::default()
                        },
                        ..KeyDefinition::new(ValueKind::Int, Value::Integer(0))
                    },
                ),
            ]),
            ..panel_schema()
        };
        v2.renames.insert(
            ConfigPath::parse("config.panel.old").unwrap(),
            ConfigPath::parse("config.panel.new").unwrap(),
        );

        let result = engine
            .register_schema(&owner, v2, SchemaOrigin::Registered, true)
            .unwrap();
        assert_eq!(result.revision, Some(2));
        assert!(
            result
                .dropped_paths
                .contains(&ConfigPath::parse("config.panel.limit").unwrap())
        );

        let new_path = ConfigPath::parse("config.panel.new").unwrap();
        let layers = engine.layers_for(&new_path);
        assert_eq!(layers.user, Some(Value::Integer(7)));
        assert_eq!(layers.override_value, Some(Value::Integer(2)));
        assert_eq!(engine.get(&new_path), Some(&Value::Integer(2)));
        assert_eq!(
            engine.get(&ConfigPath::parse("config.panel.limit").unwrap()),
            Some(&Value::Integer(0))
        );
        assert_eq!(engine.status(&namespace), NamespaceStatus::Active);
    }

    #[test]
    fn custom_key_count_and_reset_limits_are_enforced() {
        let mut engine = Engine::new();
        let owner = ProgramId::parse("org.theos.notes").unwrap();
        engine
            .register_schema(
                &owner,
                custom_schema(&owner),
                SchemaOrigin::Registered,
                true,
            )
            .unwrap();

        let mut paths = Vec::new();
        for index in 0..MAX_CUSTOM_KEYS_PER_NAMESPACE {
            let path = ConfigPath::parse(&format!("config.panel.k{index}")).unwrap();
            engine
                .set(
                    path.clone(),
                    Value::Integer(index as i64),
                    MutationOptions::default(),
                )
                .unwrap();
            paths.push(path);
        }
        let overflow = ConfigPath::parse("config.panel.overflow").unwrap();
        let error = engine
            .set(overflow, Value::Integer(1), MutationOptions::default())
            .unwrap_err();
        assert_eq!(error.code, ErrorCode::InvalidValue);

        let last = paths.pop().unwrap();
        let result = engine
            .reset(last.clone(), MutationOptions::default())
            .unwrap();
        assert_eq!(result.events[0].removed, vec![last.clone()]);
        assert_eq!(engine.get(&last), None);
    }

    #[test]
    fn dormant_namespaces_are_discovered_from_stored_layers() {
        let mut engine = Engine::new();
        let note = Namespace::parse("extensions.org_theos_note").unwrap();
        let view = Namespace::parse("extensions.org_theos_view").unwrap();
        engine
            .replace_user_layer(ConfigMap::from_entries([(
                ConfigPath::parse("extensions.org_theos_note.label").unwrap(),
                Value::String("kept".to_string()),
            )]))
            .unwrap();
        engine
            .replace_overrides_layer(ConfigMap::from_entries([(
                ConfigPath::parse("extensions.org_theos_view.label").unwrap(),
                Value::String("kept".to_string()),
            )]))
            .unwrap();

        let dormant = engine.dormant_namespaces();
        assert!(dormant.contains(&note));
        assert!(dormant.contains(&view));

        let owner = ProgramId::parse("org.theos.note").unwrap();
        let schema = Schema {
            schema_version: 1,
            namespace: note.clone(),
            owner: owner.clone(),
            custom: false,
            keys: BTreeMap::from([(
                "label".to_string(),
                KeyDefinition::new(ValueKind::String, Value::String(String::new())),
            )]),
            renames: BTreeMap::new(),
        };
        engine
            .register_schema(&owner, schema, SchemaOrigin::Registered, true)
            .unwrap();
        assert!(!engine.dormant_namespaces().contains(&note));
        assert!(engine.dormant_namespaces().contains(&view));
    }
}
