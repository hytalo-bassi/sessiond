//! Filesystem persistence and durability tracking.
//!
//! The configuration engine stays independent of the filesystem. This module
//! owns file loading, deterministic writes, atomic replacement, and the timer
//! state that decides when dirty state becomes durable. The caller drives time
//! explicitly with [`ConfigStore::tick`], so the same behavior is testable
//! without threads, sleeping, or a D-Bus event loop.

use std::collections::{BTreeMap, BTreeSet};
use std::env;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::engine::{
    ChangeOrigin, ConfigChangedEvent, Engine, MutationOptions, MutationResult, RegistrationResult,
};
use crate::error::{ConfigError, ErrorCode, Result};
use crate::layer::ConfigMap;
use crate::limits::{
    MAX_OVERRIDES_FILE_BYTES, MAX_PERSISTENCE_DELAY, MAX_PERSISTENCE_RETRY, MAX_SCHEMA_FILE_BYTES,
    MAX_USER_FILE_BYTES, MIN_PERSISTENCE_RETRY, PERSISTENCE_DEBOUNCE,
};
use crate::path::{ConfigPath, Namespace};
use crate::registry::{ProgramId, SchemaOrigin};
use crate::schema::Schema;
use crate::serialization::{
    decode_overrides, decode_schema, decode_user_yaml, encode_overrides, encode_schema,
};

/// File locations used by the persistence layer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StorePaths {
    /// Directory containing the user-edited `config.yaml`.
    pub config_dir: PathBuf,
    /// Directory containing daemon-owned state files.
    pub state_dir: PathBuf,
    /// Read-only directory containing shipped schemas.
    pub system_schema_dir: PathBuf,
}

impl StorePaths {
    /// Creates an explicit set of paths, primarily for tests and embedding.
    pub fn new(config_dir: impl Into<PathBuf>, state_dir: impl Into<PathBuf>) -> Self {
        let state_dir = state_dir.into();
        Self {
            config_dir: config_dir.into(),
            state_dir,
            system_schema_dir: PathBuf::from("/usr/share/theos/schemas.d"),
        }
    }

    /// Resolves XDG paths with the fallbacks from architecture §5.1.
    pub fn from_environment() -> Result<Self> {
        let home = env::var_os("HOME").ok_or_else(|| {
            ConfigError::invalid_config(
                "HOME is required to resolve configuration paths".to_string(),
            )
        })?;
        let home = PathBuf::from(home);
        let config_root = xdg_dir("XDG_CONFIG_HOME").unwrap_or_else(|| home.join(".config"));
        let state_root = xdg_dir("XDG_STATE_HOME").unwrap_or_else(|| home.join(".local/state"));
        Ok(Self {
            config_dir: config_root.join("theos"),
            state_dir: state_root.join("theos"),
            system_schema_dir: PathBuf::from("/usr/share/theos/schemas.d"),
        })
    }

    /// Overrides the shipped-schema directory, for tests or custom installs.
    pub fn with_system_schema_dir(mut self, directory: impl Into<PathBuf>) -> Self {
        self.system_schema_dir = directory.into();
        self
    }

    /// Returns the user-edited YAML file path.
    pub fn user_config(&self) -> PathBuf {
        self.config_dir.join("config.yaml")
    }

    /// Returns the daemon-owned overrides file path.
    pub fn overrides(&self) -> PathBuf {
        self.state_dir.join("overrides.json")
    }

    /// Returns the daemon-owned schema directory.
    pub fn state_schema_dir(&self) -> PathBuf {
        self.state_dir.join("schemas.d")
    }

    fn schema_file(&self, namespace: &Namespace) -> PathBuf {
        self.state_schema_dir()
            .join(format!("{}.json", namespace.as_str()))
    }
}

fn xdg_dir(name: &str) -> Option<PathBuf> {
    let value = env::var_os(name)?;
    let path = PathBuf::from(value);
    if path.is_absolute() { Some(path) } else { None }
}

/// Non-fatal findings from loading files at startup.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LoadReport {
    /// Schema files that were invalid and left dormant.
    pub invalid_schemas: Vec<PathBuf>,
    /// Schema files that used an unsupported wire version and were left untouched.
    pub unsupported_schemas: Vec<PathBuf>,
    /// Path of an unparseable overrides file that was renamed aside.
    pub quarantined_overrides: Option<PathBuf>,
    /// True when an overrides file used an unsupported wire version.
    pub unsupported_overrides: bool,
    /// Override entries that failed validation and were dropped individually.
    pub dropped_overrides: Vec<ConfigPath>,
    /// Errors from the user YAML file without exposure of partial values.
    pub config_errors: Vec<String>,
    /// Non-fatal findings such as preserved foreign files.
    pub warnings: Vec<String>,
}

/// Observable equivalent of the future `Persisted` signal.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PersistedEvent {
    /// Daemon lifetime that produced the write.
    pub instance_id: String,
    /// Highest revision confirmed on disk.
    pub durable_revision: u64,
}

/// Result of reloading the user file.
#[derive(Clone, Debug, PartialEq)]
pub struct ReloadResult {
    /// New global revision, unchanged when the reload is a no-op.
    pub revision: u64,
    /// Changes visible to clients, empty for a no-op reload.
    pub events: Vec<ConfigChangedEvent>,
    /// User keys hidden by an override after the reload.
    pub shadowed_paths: Vec<ConfigPath>,
    /// True when the reload did not leave pending daemon writes.
    pub durable: bool,
}

/// Health reported by the future `meta.persistence` key.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PersistenceStatus {
    Healthy,
    Retrying,
    Disabled,
}

impl PersistenceStatus {
    /// Returns the stable status name used by diagnostics.
    ///
    /// `Healthy` and `Retrying` use the architecture's `ok` and `failing`
    /// names. `Disabled` is reported when a newer-version file prevents safe
    /// writes.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Healthy => "ok",
            Self::Retrying => "failing",
            Self::Disabled => "disabled",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum DirtyFile {
    Overrides,
    Schema(Namespace),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum WriteOutcome {
    Written,
    Skipped,
}

/// Failure point used by unit tests to simulate a crash during an atomic write.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum WriteFault {
    AfterTempWrite,
    BeforeRename,
    AfterRenameBeforeDirectorySync,
}

/// Owns the engine and all daemon-written files.
///
/// Mutations are applied and broadcast-equivalent before they are durable.
/// Only successful writes advance `durable_revision`, and it never regresses.
#[derive(Debug)]
pub struct ConfigStore {
    engine: Engine,
    paths: StorePaths,
    dirty_files: BTreeSet<DirtyFile>,
    disabled_files: BTreeSet<PathBuf>,
    first_dirty_at: Option<Instant>,
    last_activity_at: Option<Instant>,
    next_retry_at: Option<Instant>,
    retry_delay: Duration,
    durable_revision: u64,
    last_overrides_bytes: Vec<u8>,
    last_schema_bytes: BTreeMap<Namespace, Vec<u8>>,
    last_error: Option<ConfigError>,
    warnings: Vec<String>,
    persisted_events: Vec<PersistedEvent>,
    write_count: u64,
    skipped_write_count: u64,
}

impl ConfigStore {
    /// Loads schemas, overrides and the user file, returning initial findings.
    ///
    /// Invalid schemas leave their namespaces dormant. An invalid overrides
    /// file is quarantined, and a file with a newer version is left untouched
    /// with persistence disabled for that file.
    pub fn open(paths: StorePaths) -> Result<(Self, LoadReport)> {
        let state_schema_dir = paths.state_schema_dir();
        fs::create_dir_all(&paths.state_dir)
            .map_err(|error| persistence_error("cannot create state directory", &error))?;
        fs::create_dir_all(&state_schema_dir)
            .map_err(|error| persistence_error("cannot create schema directory", &error))?;
        remove_overrides_temps(&paths.state_dir)?;
        remove_stale_schema_temps(&state_schema_dir)?;

        let mut store = Self {
            engine: Engine::new(),
            paths,
            dirty_files: BTreeSet::new(),
            disabled_files: BTreeSet::new(),
            first_dirty_at: None,
            last_activity_at: None,
            next_retry_at: None,
            retry_delay: MIN_PERSISTENCE_RETRY,
            durable_revision: 0,
            last_overrides_bytes: Vec::new(),
            last_schema_bytes: BTreeMap::new(),
            last_error: None,
            warnings: Vec::new(),
            persisted_events: Vec::new(),
            write_count: 0,
            skipped_write_count: 0,
        };

        let mut report = LoadReport::default();
        let system_dir = store.paths.system_schema_dir.clone();
        let mut startup_events = Vec::new();
        store.load_schema_dir(
            &system_dir,
            SchemaOrigin::System,
            &mut report,
            &mut startup_events,
        )?;
        store.load_schema_dir(
            &state_schema_dir,
            SchemaOrigin::Registered,
            &mut report,
            &mut startup_events,
        )?;
        store.load_overrides(&mut report)?;
        store.load_user_config(&mut report);

        // Initial state comes from files already on disk, so it is durable
        // without writing anything during startup.
        store.durable_revision = store.engine.revision();
        Ok((store, report))
    }

    /// Returns the engine view. Mutating through the engine would bypass
    /// persistence, so callers use the store's mutation methods instead.
    pub fn engine(&self) -> &Engine {
        &self.engine
    }

    /// Returns the current durable revision.
    pub fn durable_revision(&self) -> u64 {
        self.durable_revision
    }

    /// Returns true when at least one file is pending persistence.
    pub fn is_dirty(&self) -> bool {
        !self.dirty_files.is_empty()
    }

    /// Returns persistence health for diagnostics.
    pub fn persistence_status(&self) -> PersistenceStatus {
        if !self.disabled_files.is_empty() {
            PersistenceStatus::Disabled
        } else if self.last_error.is_some() {
            PersistenceStatus::Retrying
        } else {
            PersistenceStatus::Healthy
        }
    }

    /// Returns the last persistence failure, if any.
    pub fn last_error(&self) -> Option<&ConfigError> {
        self.last_error.as_ref()
    }

    /// Returns warnings such as copied foreign override files.
    pub fn warnings(&self) -> &[String] {
        &self.warnings
    }

    /// Returns durability events not yet observed by the caller.
    pub fn persisted_events(&self) -> &[PersistedEvent] {
        &self.persisted_events
    }

    /// Removes and returns durability events not yet observed by the caller.
    pub fn take_persisted_events(&mut self) -> Vec<PersistedEvent> {
        std::mem::take(&mut self.persisted_events)
    }

    /// Returns the number of successful file replacements.
    pub fn write_count(&self) -> u64 {
        self.write_count
    }

    /// Returns the number of writes skipped because the bytes were unchanged.
    pub fn skipped_write_count(&self) -> u64 {
        self.skipped_write_count
    }

    /// Returns the next time persistence work becomes due.
    ///
    /// The owner waits until this instant with a blocking channel receive; no
    /// periodic timer or polling loop is needed while the store is idle.
    pub fn next_persistence_deadline(&self) -> Option<Instant> {
        if self.dirty_files.is_empty() {
            return None;
        }
        let mut deadlines = Vec::new();
        if let Some(retry_at) = self.next_retry_at {
            deadlines.push(retry_at);
        }
        let has_schema_work = self
            .dirty_files
            .iter()
            .any(|file| matches!(file, DirtyFile::Schema(_)));
        if let Some(last_activity_at) = self.last_activity_at.filter(|_| !has_schema_work) {
            deadlines.push(last_activity_at + PERSISTENCE_DEBOUNCE);
        }
        if let Some(first_dirty_at) = self.first_dirty_at {
            deadlines.push(first_dirty_at + MAX_PERSISTENCE_DELAY);
        }
        deadlines.into_iter().min()
    }

    /// Commits one mutation and schedules its overrides write without flushing.
    ///
    /// The returned events are ready to broadcast before any filesystem work.
    /// Call [`ConfigStore::complete_mutation`] after broadcasting when the
    /// caller uses `wait_durable`.
    pub fn apply_set(
        &mut self,
        path: ConfigPath,
        value: crate::value::Value,
        options: MutationOptions,
        now: Instant,
    ) -> Result<MutationResult> {
        let result = self.engine.set(path, value, options)?;
        self.schedule_mutation(&result, now);
        Ok(result)
    }

    /// Applies one mutation, then optionally waits for durability.
    pub fn set(
        &mut self,
        path: ConfigPath,
        value: crate::value::Value,
        options: MutationOptions,
        now: Instant,
    ) -> Result<MutationResult> {
        let wait = options.wait_durable;
        let result = self.apply_set(path, value, options, now)?;
        self.complete_mutation(result, now, wait)
    }

    /// Commits a batch atomically and schedules one overrides write without flushing.
    pub fn apply_set_many(
        &mut self,
        values: BTreeMap<ConfigPath, crate::value::Value>,
        options: MutationOptions,
        now: Instant,
    ) -> Result<MutationResult> {
        let result = self.engine.set_many(values, options)?;
        self.schedule_mutation(&result, now);
        Ok(result)
    }

    /// Applies a batch, then optionally waits for durability.
    pub fn set_many(
        &mut self,
        values: BTreeMap<ConfigPath, crate::value::Value>,
        options: MutationOptions,
        now: Instant,
    ) -> Result<MutationResult> {
        let wait = options.wait_durable;
        let result = self.apply_set_many(values, options, now)?;
        self.complete_mutation(result, now, wait)
    }

    /// Commits a reset and schedules an overrides write without flushing.
    pub fn apply_reset(
        &mut self,
        path: ConfigPath,
        options: MutationOptions,
        now: Instant,
    ) -> Result<MutationResult> {
        let result = self.engine.reset(path, options)?;
        self.schedule_mutation(&result, now);
        Ok(result)
    }

    /// Applies a reset, then optionally waits for durability.
    pub fn reset(
        &mut self,
        path: ConfigPath,
        options: MutationOptions,
        now: Instant,
    ) -> Result<MutationResult> {
        let wait = options.wait_durable;
        let result = self.apply_reset(path, options, now)?;
        self.complete_mutation(result, now, wait)
    }

    /// Registers a schema, writing its file immediately rather than debouncing.
    pub fn register_schema(
        &mut self,
        program_id: &ProgramId,
        schema: Schema,
        origin: SchemaOrigin,
        live: bool,
        now: Instant,
    ) -> Result<RegistrationResult> {
        let namespace = schema.namespace.clone();
        let mut result = self
            .engine
            .register_schema(program_id, schema, origin, live)?;
        let Some(revision) = result.revision else {
            result.durable = self.durable_revision >= self.engine.revision();
            return Ok(result);
        };

        let path = self.paths.schema_file(&namespace);
        if self.disabled_files.contains(&path) {
            result.durable = revision <= self.durable_revision;
            return Ok(result);
        }
        let encoded = match self
            .engine
            .registry()
            .schema(&namespace)
            .ok_or_else(|| ConfigError::schema("registered schema disappeared".to_string()))
            .and_then(|validated| encode_schema(&validated.schema))
        {
            Ok(bytes) => bytes,
            Err(error) => {
                self.record_failure(error, now);
                result.durable = revision <= self.durable_revision;
                return Ok(result);
            }
        };
        let expected = self
            .last_schema_bytes
            .get(&namespace)
            .cloned()
            .unwrap_or_default();
        match self.write_schema_file(&namespace, &path, &encoded, &expected, None) {
            Ok(_) => {
                self.dirty_files
                    .remove(&DirtyFile::Schema(namespace.clone()));
                self.promote_durable();
            }
            Err(error) => {
                self.dirty_files.insert(DirtyFile::Schema(namespace));
                self.record_failure(error, now);
            }
        }
        result.durable = revision <= self.durable_revision;
        Ok(result)
    }

    /// Updates program presence without changing configuration or revisions.
    pub fn set_program_presence(&mut self, program_id: &ProgramId, live: bool) -> Vec<Namespace> {
        self.engine.set_program_presence(program_id, live)
    }

    /// Reloads the user file and shipped schemas as one atomic change.
    ///
    /// Both inputs are staged on a clone first. A parse or validation failure
    /// leaves the active configuration and revision untouched, and any changes
    /// that do apply are committed in a single revision. No daemon-owned file
    /// is written.
    pub fn reload(&mut self) -> Result<ReloadResult> {
        let path = self.paths.user_config();
        let bytes = read_bounded(&path, MAX_USER_FILE_BYTES)
            .map_err(|error| ConfigError::reload(error.to_string()))?;
        let user = match bytes {
            Some(bytes) => {
                decode_user_yaml(&bytes).map_err(|error| ConfigError::reload(error.to_string()))?
            }
            None => ConfigMap::new(),
        };

        let mut report = LoadReport::default();
        let directory = self.paths.system_schema_dir.clone();
        let schemas = self
            .read_schema_dir(&directory, &mut report)
            .map_err(|error| ConfigError::reload(error.to_string()))?;
        let mut candidate = self.engine.clone();
        let dropped = register_schema_entries(
            &mut candidate,
            schemas,
            SchemaOrigin::System,
            &mut report,
            &mut self.warnings,
            &mut Vec::new(),
        );
        candidate
            .replace_user_layer(user)
            .map_err(|error| ConfigError::reload(error.to_string()))?;
        let result =
            self.engine
                .replace_candidate_and_commit(candidate, &dropped, ChangeOrigin::Reload);

        if self.dirty_files.is_empty() && self.disabled_files.is_empty() {
            self.promote_durable();
        }
        Ok(ReloadResult {
            revision: result.revision,
            events: result.events,
            shadowed_paths: self.engine.shadowed_paths(),
            durable: result.revision <= self.durable_revision(),
        })
    }

    /// Called by the owner's timer. No internal thread or polling is used.
    pub fn tick(&mut self, now: Instant) -> Result<()> {
        if self.dirty_files.is_empty() {
            return Ok(());
        }
        if self.next_retry_at.is_some_and(|deadline| now < deadline) {
            return Ok(());
        }
        let has_schema_work = self
            .dirty_files
            .iter()
            .any(|file| matches!(file, DirtyFile::Schema(_)));
        if !has_schema_work && !self.debounce_elapsed(now) {
            return Ok(());
        }
        self.persist_dirty(now, None)
    }

    /// Bypasses the debounce and attempts all pending writes now.
    ///
    /// Returns the resulting durable revision. A failure leaves the mutation
    /// applied in memory and reports `PERSISTENCE_FAILED` or
    /// `UNSUPPORTED_PROTOCOL`.
    pub fn flush(&mut self, now: Instant) -> Result<u64> {
        if !self.disabled_files.is_empty() {
            return Err(ConfigError::unsupported(
                "persistence is disabled by an unsupported file".to_string(),
            ));
        }
        if self.dirty_files.is_empty() {
            return Ok(self.durable_revision());
        }
        self.persist_dirty(now, None)?;
        Ok(self.durable_revision())
    }

    /// Makes one final attempt during an orderly shutdown.
    pub fn shutdown(&mut self, now: Instant) {
        if let Err(error) = self.flush(now) {
            self.last_error = Some(error);
        }
    }

    /// Completes a committed mutation after its events have been broadcast.
    ///
    /// A persistence failure is returned to the caller but never rolls back the
    /// applied mutation. The store stays dirty and retries through [`Self::tick`].
    pub fn complete_mutation(
        &mut self,
        mut result: MutationResult,
        now: Instant,
        wait_durable: bool,
    ) -> Result<MutationResult> {
        if result.events.is_empty() {
            result.durable = result.revision <= self.durable_revision();
            return Ok(result);
        }
        if wait_durable {
            self.flush(now)?;
        }
        result.durable = result.revision <= self.durable_revision();
        Ok(result)
    }

    fn schedule_mutation(&mut self, result: &MutationResult, now: Instant) {
        if !result.events.is_empty() {
            self.mark_dirty(DirtyFile::Overrides, result.revision, now);
        }
    }

    fn mark_dirty(&mut self, file: DirtyFile, _revision: u64, now: Instant) {
        let path = self.path_for(&file);
        if self.disabled_files.contains(&path) {
            return;
        }
        self.dirty_files.insert(file);
        if self.first_dirty_at.is_none() {
            self.first_dirty_at = Some(now);
        }
        self.last_activity_at = Some(now);
    }

    fn path_for(&self, file: &DirtyFile) -> PathBuf {
        match file {
            DirtyFile::Overrides => self.paths.overrides(),
            DirtyFile::Schema(namespace) => self.paths.schema_file(namespace),
        }
    }

    fn debounce_elapsed(&self, now: Instant) -> bool {
        let last = self
            .last_activity_at
            .is_some_and(|at| now.duration_since(at) >= PERSISTENCE_DEBOUNCE);
        let maximum = self
            .first_dirty_at
            .is_some_and(|at| now.duration_since(at) >= MAX_PERSISTENCE_DELAY);
        last || maximum
    }

    fn persist_dirty(&mut self, now: Instant, fault: Option<WriteFault>) -> Result<()> {
        let files = self.dirty_files.iter().cloned().collect::<Vec<_>>();
        let mut first_error = None;
        for file in files {
            let outcome = match self.write_file(&file, fault) {
                Ok(outcome) => outcome,
                Err(error) => {
                    self.dirty_files.insert(file);
                    if first_error.is_none() {
                        first_error = Some(error);
                    }
                    continue;
                }
            };
            self.dirty_files.remove(&file);
            if outcome == WriteOutcome::Skipped {
                self.skipped_write_count += 1;
            }
        }
        if let Some(error) = first_error {
            self.record_failure(error, now);
            return Err(self.last_error.clone().unwrap_or_else(|| {
                ConfigError::persistence("persistence failed without a recorded error".to_string())
            }));
        }
        self.next_retry_at = None;
        self.retry_delay = MIN_PERSISTENCE_RETRY;
        self.last_error = None;
        self.first_dirty_at = None;
        self.last_activity_at = None;
        self.promote_durable();
        Ok(())
    }

    fn write_file(&mut self, file: &DirtyFile, fault: Option<WriteFault>) -> Result<WriteOutcome> {
        match file {
            DirtyFile::Overrides => {
                let path = self.paths.overrides();
                let bytes = encode_overrides(self.engine.overrides_layer())?;
                let expected = self.last_overrides_bytes.clone();
                self.write_overrides_file(&path, &bytes, &expected, fault)
            }
            DirtyFile::Schema(namespace) => {
                let path = self.paths.schema_file(namespace);
                let validated = self.engine.registry().schema(namespace).ok_or_else(|| {
                    ConfigError::schema("registered schema disappeared".to_string())
                })?;
                let bytes = encode_schema(&validated.schema)?;
                let expected = self
                    .last_schema_bytes
                    .get(namespace)
                    .cloned()
                    .unwrap_or_default();
                self.write_schema_file(namespace, &path, &bytes, &expected, fault)
            }
        }
    }

    fn write_overrides_file(
        &mut self,
        path: &Path,
        bytes: &[u8],
        expected: &[u8],
        fault: Option<WriteFault>,
    ) -> Result<WriteOutcome> {
        if bytes == expected {
            self.last_overrides_bytes = bytes.to_vec();
            return Ok(WriteOutcome::Skipped);
        }
        let on_disk = read_bounded(path, MAX_OVERRIDES_FILE_BYTES)?;
        if on_disk.as_deref() != Some(expected) {
            let external = path.with_extension("json.external");
            if let Some(foreign) = on_disk {
                fs::write(&external, foreign).map_err(|error| {
                    persistence_error("cannot preserve foreign overrides", &error)
                })?;
                self.warnings.push(format!(
                    "foreign overrides were copied to {}",
                    external.display()
                ));
            } else {
                self.warnings
                    .push("overrides file disappeared before write".to_string());
            }
        }
        let outcome = atomic_write(path, bytes, fault)?;
        self.last_overrides_bytes = bytes.to_vec();
        self.record_write(outcome);
        Ok(outcome)
    }

    fn write_schema_file(
        &mut self,
        namespace: &Namespace,
        path: &Path,
        bytes: &[u8],
        expected: &[u8],
        fault: Option<WriteFault>,
    ) -> Result<WriteOutcome> {
        if bytes == expected {
            self.last_schema_bytes
                .insert(namespace.clone(), bytes.to_vec());
            return Ok(WriteOutcome::Skipped);
        }
        let outcome = atomic_write(path, bytes, fault)?;
        self.last_schema_bytes
            .insert(namespace.clone(), bytes.to_vec());
        self.record_write(outcome);
        Ok(outcome)
    }

    fn record_write(&mut self, outcome: WriteOutcome) {
        if outcome == WriteOutcome::Written {
            self.write_count += 1;
        }
    }

    fn record_failure(&mut self, error: ConfigError, now: Instant) {
        self.last_error = Some(error);
        self.next_retry_at = now.checked_add(self.retry_delay);
        self.retry_delay = self
            .retry_delay
            .saturating_mul(2)
            .min(MAX_PERSISTENCE_RETRY);
    }

    fn promote_durable(&mut self) {
        if !self.dirty_files.is_empty() || !self.disabled_files.is_empty() {
            return;
        }
        let revision = self.engine.revision();
        if revision > self.durable_revision {
            self.durable_revision = revision;
            self.persisted_events.push(PersistedEvent {
                instance_id: self.engine.instance_id().to_string(),
                durable_revision: revision,
            });
        }
    }

    fn load_schema_dir(
        &mut self,
        directory: &Path,
        origin: SchemaOrigin,
        report: &mut LoadReport,
        events: &mut Vec<ConfigChangedEvent>,
    ) -> Result<()> {
        let schemas = self.read_schema_dir(directory, report)?;
        register_schema_entries(
            &mut self.engine,
            schemas,
            origin,
            report,
            &mut self.warnings,
            events,
        );
        Ok(())
    }

    /// Reads and decodes schema files without changing active configuration.
    fn read_schema_dir(
        &mut self,
        directory: &Path,
        report: &mut LoadReport,
    ) -> Result<Vec<(PathBuf, Schema)>> {
        let mut files = Vec::new();
        match fs::read_dir(directory) {
            Ok(entries) => {
                for entry in entries {
                    let entry = entry.map_err(|error| {
                        persistence_error("cannot read schema directory", &error)
                    })?;
                    let path = entry.path();
                    if path.extension().and_then(|extension| extension.to_str()) == Some("json") {
                        files.push(path);
                    }
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(error) => return Err(persistence_error("cannot read schema directory", &error)),
        }
        files.sort();

        let mut schemas = Vec::new();
        for path in files {
            let bytes = match read_bounded(&path, MAX_SCHEMA_FILE_BYTES) {
                Ok(Some(bytes)) => bytes,
                Ok(None) => continue,
                Err(error) => {
                    report.invalid_schemas.push(path);
                    self.warnings.push(error.to_string());
                    continue;
                }
            };
            let schema = match decode_schema(&bytes) {
                Ok(schema) => schema,
                Err(error) if error.code == ErrorCode::UnsupportedProtocol => {
                    report.unsupported_schemas.push(path.clone());
                    self.disabled_files.insert(path);
                    continue;
                }
                Err(error) => {
                    report.invalid_schemas.push(path);
                    self.warnings.push(error.to_string());
                    continue;
                }
            };
            if path.file_stem().and_then(|stem| stem.to_str()) != Some(schema.namespace.as_str()) {
                report.invalid_schemas.push(path);
                continue;
            }
            schemas.push((path, schema));
        }
        Ok(schemas)
    }

    fn load_overrides(&mut self, report: &mut LoadReport) -> Result<()> {
        let path = self.paths.overrides();
        let Some(bytes) = read_bounded(&path, MAX_OVERRIDES_FILE_BYTES)? else {
            self.last_overrides_bytes.clear();
            return Ok(());
        };
        let decoded = decode_overrides(&bytes);
        if matches!(
            &decoded,
            Err(error) if error.code == ErrorCode::UnsupportedProtocol
        ) {
            report.unsupported_overrides = true;
            self.disabled_files.insert(path);
            self.last_overrides_bytes = bytes;
            return Ok(());
        }
        match decoded.and_then(|layer| self.engine.replace_overrides_layer(layer)) {
            Ok(dropped) => {
                report.dropped_overrides = dropped;
                self.last_overrides_bytes = bytes;
            }
            Err(error) => {
                let quarantined = quarantine_file(&path)?;
                report.quarantined_overrides = Some(quarantined);
                self.last_overrides_bytes.clear();
                self.warnings.push(error.to_string());
            }
        }
        Ok(())
    }

    fn load_user_config(&mut self, report: &mut LoadReport) {
        let path = self.paths.user_config();
        let bytes = match read_bounded(&path, MAX_USER_FILE_BYTES) {
            Ok(Some(bytes)) => bytes,
            Ok(None) => return,
            Err(error) => {
                report.config_errors.push(error.to_string());
                return;
            }
        };
        if let Err(error) =
            decode_user_yaml(&bytes).and_then(|layer| self.engine.replace_user_layer(layer))
        {
            report.config_errors.push(error.to_string());
        }
    }
}

/// Registers staged schemas without letting one bad file abort the batch.
fn register_schema_entries(
    engine: &mut Engine,
    entries: Vec<(PathBuf, Schema)>,
    origin: SchemaOrigin,
    report: &mut LoadReport,
    warnings: &mut Vec<String>,
    events: &mut Vec<ConfigChangedEvent>,
) -> Vec<ConfigPath> {
    let mut dropped = Vec::new();
    for (path, schema) in entries {
        let owner = schema.owner.clone();
        match engine.register_schema(&owner, schema, origin, false) {
            Ok(registration) => {
                events.extend(registration.events);
                dropped.extend(registration.dropped_paths);
            }
            Err(error) => {
                report.invalid_schemas.push(path);
                warnings.push(error.to_string());
            }
        }
    }
    dropped
}

fn persistence_error(context: &str, error: &std::io::Error) -> ConfigError {
    ConfigError::persistence(format!("{context}: {error}"))
}

fn read_bounded(path: &Path, limit: usize) -> Result<Option<Vec<u8>>> {
    let file = match File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(persistence_error("cannot open file", &error)),
    };
    let mut bytes = Vec::new();
    file.take(limit.saturating_add(1) as u64)
        .read_to_end(&mut bytes)
        .map_err(|error| persistence_error("cannot read file", &error))?;
    if bytes.len() > limit {
        return Err(ConfigError::invalid_config(format!(
            "file {} exceeds size limit {limit}",
            path.display()
        )));
    }
    Ok(Some(bytes))
}

fn atomic_write(path: &Path, bytes: &[u8], fault: Option<WriteFault>) -> Result<WriteOutcome> {
    let parent = path.parent().ok_or_else(|| {
        ConfigError::persistence(format!("file {} has no parent directory", path.display()))
    })?;
    fs::create_dir_all(parent)
        .map_err(|error| persistence_error("cannot create parent directory", &error))?;
    let temp = temp_path(path);
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&temp)
        .map_err(|error| persistence_error("cannot create temporary file", &error))?;
    if let Err(error) = file.write_all(bytes).and_then(|()| file.sync_all()) {
        let _ = fs::remove_file(&temp);
        return Err(persistence_error("cannot write temporary file", &error));
    }
    drop(file);

    if fault == Some(WriteFault::AfterTempWrite) || fault == Some(WriteFault::BeforeRename) {
        let _ = fs::remove_file(&temp);
        return Err(ConfigError::persistence(
            "simulated failure before atomic replacement".to_string(),
        ));
    }
    if let Err(error) = fs::rename(&temp, path) {
        let _ = fs::remove_file(&temp);
        return Err(persistence_error("cannot replace file atomically", &error));
    }
    if fault == Some(WriteFault::AfterRenameBeforeDirectorySync) {
        return Err(ConfigError::persistence(
            "simulated failure before directory sync".to_string(),
        ));
    }
    let directory = File::open(parent)
        .map_err(|error| persistence_error("cannot open directory for sync", &error))?;
    directory
        .sync_all()
        .map_err(|error| persistence_error("cannot sync directory", &error))?;
    Ok(WriteOutcome::Written)
}

fn remove_overrides_temps(dir: &Path) -> Result<()> {
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(persistence_error("cannot read state directory", &error)),
    };
    for entry in entries {
        let entry =
            entry.map_err(|error| persistence_error("cannot read state directory", &error))?;
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if name.starts_with(".overrides.json.tmp-")
            && entry
                .file_type()
                .map_err(|error| persistence_error("cannot inspect stale file", &error))?
                .is_file()
        {
            fs::remove_file(entry.path())
                .map_err(|error| persistence_error("cannot remove stale temporary file", &error))?;
        }
    }
    Ok(())
}

fn remove_stale_schema_temps(dir: &Path) -> Result<()> {
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(persistence_error("cannot read schema directory", &error)),
    };
    for entry in entries {
        let entry =
            entry.map_err(|error| persistence_error("cannot read schema directory", &error))?;
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if name.starts_with('.') && name.contains(".tmp-") {
            let file_type = entry
                .file_type()
                .map_err(|error| persistence_error("cannot inspect stale file", &error))?;
            if file_type.is_file() {
                fs::remove_file(entry.path()).map_err(|error| {
                    persistence_error("cannot remove stale temporary file", &error)
                })?;
            }
        }
    }
    Ok(())
}

fn temp_path(path: &Path) -> PathBuf {
    let name = path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| "config".to_string());
    let temp_name = format!(".{name}.tmp-{}", random_suffix());
    path.with_file_name(temp_name)
}

fn random_suffix() -> String {
    if let Ok(mut source) = File::open("/dev/urandom") {
        let mut bytes = [0u8; 8];
        if source.read_exact(&mut bytes).is_ok() {
            return bytes.iter().map(|byte| format!("{byte:02x}")).collect();
        }
    }
    // Fallback for systems without /dev/urandom: still unique within a process.
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let counter = COUNTER.fetch_add(1, Ordering::Relaxed);
    format!("{:x}-{:x}-{:x}", std::process::id(), unix_nanos(), counter)
}

fn quarantine_file(path: &Path) -> Result<PathBuf> {
    let name = path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| "overrides.json".to_string());
    let base = format!("{name}.corrupt-{}", unix_nanos());
    let mut candidate = path.with_file_name(&base);
    let mut suffix = 1;
    while candidate.exists() {
        candidate = path.with_file_name(format!("{base}-{suffix}"));
        suffix += 1;
    }
    fs::rename(path, &candidate)
        .map_err(|error| persistence_error("cannot quarantine corrupt overrides", &error))?;
    Ok(candidate)
}

fn unix_nanos() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn atomic_write_failure_keeps_old_target_and_removes_temp() {
        let root = std::env::temp_dir().join(format!(
            "theos-sessiond-atomic-{}-{}",
            std::process::id(),
            unix_nanos()
        ));
        fs::create_dir_all(&root).unwrap();
        let target = root.join("overrides.json");
        fs::write(&target, b"old").unwrap();

        let error = atomic_write(&target, b"new", Some(WriteFault::AfterTempWrite)).unwrap_err();
        assert_eq!(error.code, ErrorCode::PersistenceFailed);
        assert_eq!(fs::read(&target).unwrap(), b"old");
        assert_eq!(fs::read_dir(&root).unwrap().count(), 1);

        atomic_write(&target, b"new", None).unwrap();
        assert_eq!(fs::read(&target).unwrap(), b"new");
        let mode = fs::metadata(&target).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);

        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn atomic_write_reports_failure_before_directory_sync() {
        let root = std::env::temp_dir().join(format!(
            "theos-sessiond-sync-{}-{}",
            std::process::id(),
            unix_nanos()
        ));
        fs::create_dir_all(&root).unwrap();
        let target = root.join("overrides.json");

        let error = atomic_write(
            &target,
            b"new",
            Some(WriteFault::AfterRenameBeforeDirectorySync),
        )
        .unwrap_err();
        assert_eq!(error.code, ErrorCode::PersistenceFailed);
        assert_eq!(fs::read(&target).unwrap(), b"new");

        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn stale_temporary_files_are_removed() {
        let root = std::env::temp_dir().join(format!(
            "theos-sessiond-stale-{}-{}",
            std::process::id(),
            unix_nanos()
        ));
        fs::create_dir_all(&root).unwrap();
        let stale = root.join(".overrides.json.tmp-old");
        fs::write(&stale, b"partial").unwrap();

        remove_overrides_temps(&root).unwrap();

        assert!(!stale.exists());
        fs::remove_dir_all(root).unwrap();
    }
}
