//! Configuration engine, persistence layer and D-Bus adapter for Theos Session Manager.
//!
//! This crate implements configuration values, strict schemas, layer merging,
//! ownership lifecycle, mutations, reset, `SetMany`, revisions, file loading,
//! atomic writes, and durability tracking. The D-Bus adapter exposes that state
//! through the public service API; the `theosctl` client uses only that API,
//! so configuration rules stay in one place. Core behavior is testable in-process.

pub mod cli;
pub mod daemon;
pub mod dbus;
pub mod engine;
pub mod error;
pub mod layer;
pub mod limits;
pub mod path;
pub mod persistence;
pub mod registry;
pub mod revision;
pub mod schema;
pub mod serialization;
pub mod sync;
pub mod value;
pub mod watch;

pub use dbus::{
    CONFIG_INTERFACE, ClientError, ConfigChange, KeyRead, MANAGER_INTERFACE, MutationOutcome,
    OBJECT_PATH, REGISTRY_INTERFACE, SERVICE_NAME, SessionClient, SessionDaemon, SessionError,
    Snapshot, mutation_options, serve, serve_on,
};
pub use engine::{
    ChangeOrigin, ConfigChangedEvent, Engine, MutationOptions, MutationResult, RegistrationResult,
};
pub use error::{ConfigError, ErrorCode, Result};
pub use layer::{ConfigMap, LayerValues, Layers};
pub use path::{ConfigPath, Namespace};
pub use persistence::{
    ConfigStore, LoadReport, PersistedEvent, PersistenceStatus, ReloadResult, StorePaths,
};
pub use registry::{
    NamespaceInfo, NamespaceStatus, ProgramId, RegisterEffect, Registry, SchemaOrigin,
};
pub use revision::{CommitRevision, RevisionState};
pub use schema::{Constraints, KeyDefinition, Schema, ValidatedSchema, ValueKind};
pub use serialization::SUPPORTED_SCHEMA_VERSION;
pub use sync::{
    ApplyResult, EventBuffer, RetryBudget, SessionSync, SyncEvent, SyncState, snapshot_data,
};
pub use value::Value;
