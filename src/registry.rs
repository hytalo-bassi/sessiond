//! Namespace ownership and program-presence rules.
//!
//! Ownership is stored with the schema, not with a live connection. A program
//! disappearing changes status from `active` to `inactive` but never deletes
//! configuration or releases the namespace.

use std::collections::BTreeMap;

use crate::error::{ConfigError, Result};
use crate::limits::MAX_REGISTERED_NAMESPACES;
use crate::path::{ConfigPath, Namespace, is_valid_segment};
use crate::schema::{Schema, ValidatedSchema};

/// A stable reverse-DNS program identity.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ProgramId(String);

impl ProgramId {
    /// Parses and validates a program ID.
    pub fn parse(input: &str) -> Result<Self> {
        let segments = input.split('.').collect::<Vec<_>>();
        if segments.len() < 2 || !segments.iter().all(|segment| is_valid_segment(segment)) {
            return Err(ConfigError::invalid_value(format!(
                "invalid program_id {input:?}"
            )));
        }
        Ok(Self(input.to_string()))
    }

    /// Returns the program ID as a string.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// Lifecycle status of a namespace.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NamespaceStatus {
    Active,
    Inactive,
    Dormant,
}

impl NamespaceStatus {
    /// Returns the stable status name.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Active => "active",
            Self::Inactive => "inactive",
            Self::Dormant => "dormant",
        }
    }
}

/// Where a schema came from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SchemaOrigin {
    System,
    Registered,
}

/// Observable namespace metadata.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NamespaceInfo {
    pub namespace: Namespace,
    pub owner: ProgramId,
    pub status: NamespaceStatus,
    pub schema_version: u64,
}

#[derive(Clone, Debug)]
struct NamespaceEntry {
    schema: ValidatedSchema,
    origin: SchemaOrigin,
    live: bool,
}

/// Result of registering a schema.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RegisterEffect {
    Created,
    Identical,
    Upgraded,
}

/// In-memory namespace registry.
#[derive(Clone, Debug, Default)]
pub struct Registry {
    entries: BTreeMap<Namespace, NamespaceEntry>,
}

impl Registry {
    /// Creates an empty registry.
    pub fn new() -> Self {
        Self::default()
    }

    /// Returns the validated schema of a namespace, if one is loaded.
    pub fn schema(&self, namespace: &Namespace) -> Option<&ValidatedSchema> {
        self.entries.get(namespace).map(|entry| &entry.schema)
    }

    /// Returns the lifecycle status of a namespace.
    pub fn status(&self, namespace: &Namespace) -> NamespaceStatus {
        match self.entries.get(namespace) {
            Some(entry) if entry.live => NamespaceStatus::Active,
            Some(_) => NamespaceStatus::Inactive,
            None => NamespaceStatus::Dormant,
        }
    }

    /// Returns true when a program with this ID is currently live.
    pub fn is_live(&self, program_id: &ProgramId) -> bool {
        self.entries
            .values()
            .any(|entry| entry.schema.owner() == program_id && entry.live)
    }

    /// Returns deterministic metadata for every loaded namespace.
    pub fn namespace_info(&self) -> Vec<NamespaceInfo> {
        self.entries
            .iter()
            .map(|(namespace, entry)| NamespaceInfo {
                namespace: namespace.clone(),
                owner: entry.schema.owner().clone(),
                status: if entry.live {
                    NamespaceStatus::Active
                } else {
                    NamespaceStatus::Inactive
                },
                schema_version: entry.schema.schema.schema_version,
            })
            .collect()
    }

    /// Registers a schema and enforces ownership and version rules.
    ///
    /// Callers pass `live` explicitly because this library has no D-Bus sender
    /// information. The future D-Bus adapter derives it from `GetNameOwner`.
    pub fn register(
        &mut self,
        program_id: &ProgramId,
        schema: Schema,
        origin: SchemaOrigin,
        live: bool,
    ) -> Result<RegisterEffect> {
        let validated = schema.validate()?;
        if validated.owner() != program_id {
            return Err(ConfigError::namespace_conflict(format!(
                "program {} cannot register schema owned by {}",
                program_id.as_str(),
                validated.owner().as_str()
            )));
        }
        if validated.namespace().is_extension()
            && Namespace::for_program(program_id.as_str())? != *validated.namespace()
        {
            return Err(ConfigError::namespace_conflict(format!(
                "program {} cannot register {}",
                program_id.as_str(),
                validated.namespace().as_str()
            )));
        }

        match self.entries.get_mut(validated.namespace()) {
            Some(entry) => {
                if entry.schema.owner() != program_id {
                    return Err(ConfigError::namespace_conflict(format!(
                        "namespace {} is owned by {}",
                        validated.namespace().as_str(),
                        entry.schema.owner().as_str()
                    )));
                }
                let old = entry.schema.clone();
                match validated
                    .schema
                    .schema_version
                    .cmp(&old.schema.schema_version)
                {
                    std::cmp::Ordering::Less => Err(ConfigError::unsupported(
                        "schema version is older than the registered version".to_string(),
                    )),
                    std::cmp::Ordering::Equal => {
                        if old == validated {
                            // Re-registration is idempotent for stored schema
                            // and revisions, but a live caller has observed
                            // presence and may transition an inactive namespace
                            // back to active without changing configuration.
                            entry.live = live;
                            Ok(RegisterEffect::Identical)
                        } else {
                            Err(ConfigError::unsupported(
                                "schema changed without a version bump".to_string(),
                            ))
                        }
                    }
                    std::cmp::Ordering::Greater => {
                        ensure_compatible_upgrade(&old, &validated, entry.origin)?;
                        entry.schema = validated;
                        // A shipped-schema refresh is a file read, not a bus
                        // presence event. It must not mark a still-running
                        // owner inactive.
                        if origin != SchemaOrigin::System || live {
                            entry.live = live;
                        }
                        Ok(RegisterEffect::Upgraded)
                    }
                }
            }
            None => {
                if self.entries.len() >= MAX_REGISTERED_NAMESPACES {
                    return Err(ConfigError::invalid_config(format!(
                        "registered namespace limit {MAX_REGISTERED_NAMESPACES} reached"
                    )));
                }
                self.entries.insert(
                    validated.namespace().clone(),
                    NamespaceEntry {
                        schema: validated,
                        origin,
                        live,
                    },
                );
                Ok(RegisterEffect::Created)
            }
        }
    }

    /// Updates live status for all namespaces owned by a program.
    ///
    /// Presence changes do not create config revisions or alter stored values.
    pub fn set_presence(&mut self, program_id: &ProgramId, live: bool) -> Vec<Namespace> {
        let mut changed = Vec::new();
        for (namespace, entry) in &mut self.entries {
            if entry.schema.owner() == program_id && entry.live != live {
                entry.live = live;
                changed.push(namespace.clone());
            }
        }
        changed
    }

    /// Returns the origin of a loaded schema.
    pub fn origin(&self, namespace: &Namespace) -> Option<SchemaOrigin> {
        self.entries.get(namespace).map(|entry| entry.origin)
    }
}

/// Checks that a schema upgrade preserves every declared key.
///
/// A system-provided schema fixes the owner and declared keys. Registration
/// may add keys but must keep each system key under its original name and
/// type. Registered schemas may rename a key when the incoming schema declares
/// the migration in `renames`.
fn ensure_compatible_upgrade(
    old: &ValidatedSchema,
    new: &ValidatedSchema,
    old_origin: SchemaOrigin,
) -> Result<()> {
    if old.owner() != new.owner() || old.custom() != new.custom() {
        return Err(ConfigError::unsupported(
            "schema owner and custom flag cannot change".to_string(),
        ));
    }
    for old_path in old.declared_paths() {
        let Some(old_definition) = old.definition(&old_path) else {
            continue;
        };
        let replacement = if old_origin == SchemaOrigin::System {
            new.definition(&old_path)
        } else {
            let full_path =
                ConfigPath::parse(&format!("{}.{}", old.namespace().as_str(), old_path))?;
            new.definition(&old_path).or_else(|| {
                // The incoming schema declares the migration from its
                // predecessor; the old schema has no knowledge of the new name.
                let renamed = new.schema.renames.get(&full_path)?;
                let renamed_relative = renamed.relative_key().ok()?;
                new.definition(&renamed_relative)
            })
        }
        .ok_or_else(|| {
            ConfigError::unsupported(format!("schema upgrade removed declared key {old_path:?}"))
        })?;
        if replacement.kind != old_definition.kind {
            return Err(ConfigError::unsupported(format!(
                "schema upgrade retyped declared key {old_path:?}"
            )));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::schema::{KeyDefinition, ValueKind};
    use crate::value::Value;
    use std::collections::BTreeMap;

    fn schema(namespace: &str, owner: &str, version: u64) -> Schema {
        Schema {
            schema_version: version,
            namespace: Namespace::parse(namespace).unwrap(),
            owner: ProgramId::parse(owner).unwrap(),
            custom: false,
            keys: BTreeMap::from([(
                "height".to_string(),
                KeyDefinition::new(ValueKind::Int, Value::Integer(32)),
            )]),
            renames: BTreeMap::new(),
        }
    }

    #[test]
    fn ownership_survives_program_disappearance() {
        let owner = ProgramId::parse("org.theos.panel").unwrap();
        let mut registry = Registry::new();
        assert_eq!(
            registry
                .register(
                    &owner,
                    schema("config.panel", owner.as_str(), 1),
                    SchemaOrigin::System,
                    true
                )
                .unwrap(),
            RegisterEffect::Created
        );
        assert_eq!(
            registry.status(&Namespace::parse("config.panel").unwrap()),
            NamespaceStatus::Active
        );

        registry.set_presence(&owner, false);
        assert_eq!(
            registry.status(&Namespace::parse("config.panel").unwrap()),
            NamespaceStatus::Inactive
        );
        assert!(
            registry
                .schema(&Namespace::parse("config.panel").unwrap())
                .is_some()
        );

        let other = ProgramId::parse("org.other.panel").unwrap();
        assert!(
            registry
                .register(
                    &other,
                    schema("config.panel", other.as_str(), 2),
                    SchemaOrigin::Registered,
                    true
                )
                .is_err()
        );
    }

    #[test]
    fn identical_registration_refreshes_presence_without_a_revision() {
        let owner = ProgramId::parse("org.theos.panel").unwrap();
        let namespace = Namespace::parse("config.panel").unwrap();
        let mut registry = Registry::new();
        registry
            .register(
                &owner,
                schema("config.panel", owner.as_str(), 1),
                SchemaOrigin::Registered,
                false,
            )
            .unwrap();
        assert_eq!(registry.status(&namespace), NamespaceStatus::Inactive);

        assert_eq!(
            registry
                .register(
                    &owner,
                    schema("config.panel", owner.as_str(), 1),
                    SchemaOrigin::Registered,
                    true,
                )
                .unwrap(),
            RegisterEffect::Identical
        );
        assert_eq!(registry.status(&namespace), NamespaceStatus::Active);
    }

    #[test]
    fn system_schema_upgrade_preserves_presence() {
        let owner = ProgramId::parse("org.theos.panel").unwrap();
        let namespace = Namespace::parse("config.panel").unwrap();
        let mut registry = Registry::new();
        registry
            .register(
                &owner,
                schema("config.panel", owner.as_str(), 1),
                SchemaOrigin::Registered,
                true,
            )
            .unwrap();

        registry
            .register(
                &owner,
                schema("config.panel", owner.as_str(), 2),
                SchemaOrigin::System,
                false,
            )
            .unwrap();

        assert_eq!(registry.status(&namespace), NamespaceStatus::Active);
    }

    fn validated_schema(
        namespace: &str,
        owner: &str,
        version: u64,
        custom: bool,
        key: &str,
        kind: ValueKind,
        default: Value,
    ) -> ValidatedSchema {
        Schema {
            schema_version: version,
            namespace: Namespace::parse(namespace).unwrap(),
            owner: ProgramId::parse(owner).unwrap(),
            custom,
            keys: BTreeMap::from([(key.to_string(), KeyDefinition::new(kind, default))]),
            renames: BTreeMap::new(),
        }
        .validate()
        .expect("schema is valid")
    }

    #[test]
    fn registry_accessors_report_status_and_origin() {
        let owner = ProgramId::parse("org.theos.panel").unwrap();
        let namespace = Namespace::parse("config.panel").unwrap();
        let mut registry = Registry::new();
        assert_eq!(NamespaceStatus::Active.as_str(), "active");
        assert_eq!(NamespaceStatus::Inactive.as_str(), "inactive");
        assert_eq!(NamespaceStatus::Dormant.as_str(), "dormant");
        assert_eq!(registry.status(&namespace), NamespaceStatus::Dormant);
        assert!(registry.namespace_info().is_empty());

        registry
            .register(
                &owner,
                schema("config.panel", owner.as_str(), 1),
                SchemaOrigin::Registered,
                true,
            )
            .unwrap();
        assert!(registry.is_live(&owner));
        assert_eq!(registry.origin(&namespace), Some(SchemaOrigin::Registered));
        let info = registry.namespace_info();
        assert_eq!(info.len(), 1);
        assert_eq!(info[0].status, NamespaceStatus::Active);
        assert_eq!(info[0].schema_version, 1);

        assert!(registry.set_presence(&owner, true).is_empty());
        assert_eq!(
            registry.set_presence(&owner, false),
            vec![namespace.clone()]
        );
        assert!(!registry.is_live(&owner));
        assert_eq!(
            registry.namespace_info()[0].status,
            NamespaceStatus::Inactive
        );
    }

    #[test]
    fn register_rejects_invalid_ownership_and_versions() {
        let owner = ProgramId::parse("org.theos.panel").unwrap();
        let mut registry = Registry::new();
        assert!(ProgramId::parse("single").is_err());
        assert!(ProgramId::parse("org.Bad.panel").is_err());

        let wrong_owner = schema("config.panel", "org.other.panel", 1);
        assert!(
            registry
                .register(&owner, wrong_owner, SchemaOrigin::System, true)
                .is_err()
        );

        let extension = Namespace::for_program(owner.as_str()).unwrap();
        let mut other_extension = schema(extension.as_str(), "org.other.panel", 1);
        other_extension.namespace = extension.clone();
        let other = ProgramId::parse("org.other.panel").unwrap();
        assert!(
            registry
                .register(&other, other_extension, SchemaOrigin::Registered, true)
                .is_err()
        );

        registry
            .register(
                &owner,
                schema("config.panel", owner.as_str(), 2),
                SchemaOrigin::Registered,
                true,
            )
            .unwrap();
        assert!(
            registry
                .register(
                    &owner,
                    schema("config.panel", owner.as_str(), 1),
                    SchemaOrigin::Registered,
                    true,
                )
                .is_err()
        );
        let mut changed = schema("config.panel", owner.as_str(), 2);
        changed.keys.get_mut("height").unwrap().default = Value::Integer(64);
        assert!(
            registry
                .register(&owner, changed, SchemaOrigin::Registered, true)
                .is_err()
        );
        assert_eq!(
            registry
                .register(
                    &owner,
                    schema("config.panel", owner.as_str(), 2),
                    SchemaOrigin::Registered,
                    true,
                )
                .unwrap(),
            RegisterEffect::Identical
        );
    }

    #[test]
    fn compatible_upgrades_allow_renames_but_reject_unsafe_changes() {
        let old = validated_schema(
            "config.panel",
            "org.theos.panel",
            1,
            false,
            "old",
            ValueKind::Int,
            Value::Integer(1),
        );
        let mut renamed = validated_schema(
            "config.panel",
            "org.theos.panel",
            2,
            false,
            "new",
            ValueKind::Int,
            Value::Integer(1),
        );
        renamed.schema.renames.insert(
            ConfigPath::parse("config.panel.old").unwrap(),
            ConfigPath::parse("config.panel.new").unwrap(),
        );
        assert!(ensure_compatible_upgrade(&old, &renamed, SchemaOrigin::Registered).is_ok());
        assert!(ensure_compatible_upgrade(&old, &renamed, SchemaOrigin::System).is_err());

        let mut additive = old.schema.clone();
        additive.schema_version = 2;
        additive.keys.insert(
            "extra".to_string(),
            KeyDefinition::new(ValueKind::String, Value::String(String::new())),
        );
        let additive = additive.validate().expect("additive schema is valid");
        assert!(ensure_compatible_upgrade(&old, &additive, SchemaOrigin::System).is_ok());

        let custom = validated_schema(
            "config.panel",
            "org.theos.panel",
            2,
            true,
            "old",
            ValueKind::Int,
            Value::Integer(1),
        );
        assert!(ensure_compatible_upgrade(&old, &custom, SchemaOrigin::Registered).is_err());

        let retyped = validated_schema(
            "config.panel",
            "org.theos.panel",
            2,
            false,
            "old",
            ValueKind::Bool,
            Value::Bool(true),
        );
        assert!(ensure_compatible_upgrade(&old, &retyped, SchemaOrigin::Registered).is_err());

        let removed = validated_schema(
            "config.panel",
            "org.theos.panel",
            2,
            false,
            "other",
            ValueKind::Int,
            Value::Integer(1),
        );
        assert!(ensure_compatible_upgrade(&old, &removed, SchemaOrigin::Registered).is_err());

        let owner = ProgramId::parse(old.owner().as_str()).unwrap();
        let mut registry = Registry::new();
        registry
            .register(&owner, old.schema.clone(), SchemaOrigin::System, true)
            .unwrap();
        assert!(
            registry
                .register(
                    &owner,
                    renamed.schema.clone(),
                    SchemaOrigin::Registered,
                    true,
                )
                .is_err(),
            "registration cannot rename a system-declared key"
        );
        assert_eq!(
            registry
                .register(
                    &owner,
                    additive.schema.clone(),
                    SchemaOrigin::Registered,
                    true,
                )
                .unwrap(),
            RegisterEffect::Upgraded
        );
    }

    #[test]
    fn registered_namespace_limit_is_enforced() {
        let owner = ProgramId::parse("org.theos.panel").unwrap();
        let mut registry = Registry::new();
        for index in 0..MAX_REGISTERED_NAMESPACES {
            registry
                .register(
                    &owner,
                    schema(&format!("config.ns{index}"), owner.as_str(), 1),
                    SchemaOrigin::System,
                    true,
                )
                .unwrap();
        }
        let error = registry
            .register(
                &owner,
                schema("config.overflow", owner.as_str(), 1),
                SchemaOrigin::System,
                true,
            )
            .unwrap_err();
        assert_eq!(error.code, crate::error::ErrorCode::InvalidConfig);
    }
}
