use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use theos_sessiond::engine::MutationOptions;
use theos_sessiond::error::ErrorCode;
use theos_sessiond::layer::ConfigMap;
use theos_sessiond::limits::{MAX_USER_FILE_BYTES, MAX_USER_FILE_DEPTH, PERSISTENCE_DEBOUNCE};
use theos_sessiond::path::{ConfigPath, Namespace};
use theos_sessiond::persistence::{ConfigStore, PersistenceStatus, StorePaths};
use theos_sessiond::registry::{ProgramId, SchemaOrigin};
use theos_sessiond::schema::{KeyDefinition, Schema, ValueKind};
use theos_sessiond::serialization::{
    decode_overrides, decode_schema, decode_user_yaml, encode_overrides, encode_schema,
};
use theos_sessiond::value::Value;

struct TestRoot {
    path: PathBuf,
}

impl TestRoot {
    fn new(label: &str) -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let sequence = NEXT.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "theos-sessiond-{label}-{}-{sequence}",
            std::process::id()
        ));
        if path.exists() {
            fs::remove_dir_all(&path).expect("test root can be removed");
        }
        fs::create_dir_all(&path).expect("test root can be created");
        Self { path }
    }

    fn config_dir(&self) -> PathBuf {
        self.path.join("config")
    }

    fn state_dir(&self) -> PathBuf {
        self.path.join("state")
    }

    fn system_dir(&self) -> PathBuf {
        self.path.join("system-schemas")
    }

    fn paths(&self) -> StorePaths {
        StorePaths::new(self.config_dir(), self.state_dir())
            .with_system_schema_dir(self.system_dir())
    }

    fn write_schema(&self, directory: &Path, schema: &Schema) {
        fs::create_dir_all(directory).expect("schema directory can be created");
        let file = directory.join(format!("{}.json", schema.namespace.as_str()));
        fs::write(file, encode_schema(schema).expect("schema encodes")).expect("schema is written");
    }

    fn write_overrides(&self, layer: &ConfigMap) {
        fs::create_dir_all(self.state_dir()).expect("state directory can be created");
        let bytes = encode_overrides(layer).expect("overrides encode");
        fs::write(self.paths().overrides(), bytes).expect("overrides are written");
    }

    fn write_user_yaml(&self, text: &str) {
        fs::create_dir_all(self.config_dir()).expect("config directory can be created");
        fs::write(self.paths().user_config(), text).expect("user file is written");
    }
}

impl Drop for TestRoot {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn path(text: &str) -> ConfigPath {
    ConfigPath::parse(text).expect("valid test path")
}

fn panel_schema(version: u64, height: i64) -> Schema {
    Schema {
        schema_version: version,
        namespace: Namespace::parse("config.panel").expect("panel namespace"),
        owner: ProgramId::parse("org.theos.panel").expect("panel owner"),
        custom: false,
        keys: BTreeMap::from([(
            "height".to_string(),
            KeyDefinition::new(ValueKind::Int, Value::Integer(height)),
        )]),
        renames: BTreeMap::new(),
    }
}

fn panel_schema_with_enabled(version: u64, height: i64) -> Schema {
    Schema {
        schema_version: version,
        keys: BTreeMap::from([
            (
                "height".to_string(),
                KeyDefinition::new(ValueKind::Int, Value::Integer(height)),
            ),
            (
                "enabled".to_string(),
                KeyDefinition::new(ValueKind::Bool, Value::Bool(true)),
            ),
        ]),
        ..panel_schema(version, height)
    }
}

fn osd_schema() -> Schema {
    Schema {
        schema_version: 1,
        namespace: Namespace::parse("config.osd").expect("osd namespace"),
        owner: ProgramId::parse("org.theos.osd").expect("osd owner"),
        custom: false,
        keys: BTreeMap::from([(
            "duration".to_string(),
            KeyDefinition::new(ValueKind::Int, Value::Integer(1200)),
        )]),
        renames: BTreeMap::new(),
    }
}

fn string_schema() -> Schema {
    Schema {
        schema_version: 1,
        namespace: Namespace::parse("config.panel").expect("panel namespace"),
        owner: ProgramId::parse("org.theos.panel").expect("panel owner"),
        custom: false,
        keys: BTreeMap::from([
            (
                "label".to_string(),
                KeyDefinition::new(ValueKind::String, Value::String(String::new())),
            ),
            (
                "mode".to_string(),
                KeyDefinition::new(ValueKind::String, Value::String(String::new())),
            ),
            (
                "enabled".to_string(),
                KeyDefinition::new(ValueKind::Bool, Value::Bool(false)),
            ),
        ]),
        renames: BTreeMap::new(),
    }
}

fn overrides_layer(height: i64) -> ConfigMap {
    ConfigMap::from_entries([(path("config.panel.height"), Value::Integer(height))])
}

fn temporary_files(directory: &Path) -> Vec<PathBuf> {
    fs::read_dir(directory)
        .expect("state directory can be read")
        .filter_map(|entry| entry.ok().map(|entry| entry.path()))
        .filter(|path| {
            path.file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.starts_with(".overrides.json.tmp-"))
        })
        .collect()
}

#[test]
fn yaml_core_schema_keeps_yes_and_on_as_strings() {
    let _schema = string_schema().validate().expect("string schema validates");
    let layer = decode_user_yaml(
        b"schema_version: 1\nconfig:\n  panel:\n    label: yes\n    mode: on\n    enabled: true\n",
    )
    .expect("YAML 1.2 core input parses");

    assert_eq!(
        layer.get(&path("config.panel.label")),
        Some(&Value::String("yes".to_string()))
    );
    assert_eq!(
        layer.get(&path("config.panel.mode")),
        Some(&Value::String("on".to_string()))
    );
    assert_eq!(
        layer.get(&path("config.panel.enabled")),
        Some(&Value::Bool(true))
    );
}

#[test]
fn yaml_policy_rejects_unsafe_documents() {
    assert!(
        decode_user_yaml(b"schema_version: 1\nconfig:\n  panel:\n    height: 32\n    height: 33\n")
            .is_err(),
        "duplicate keys must be rejected"
    );
    assert!(
        decode_user_yaml(
            b"schema_version: 1\nconfig:\n  panel:\n    height: &h 32\n    enabled: *h\n"
        )
        .is_err(),
        "anchors and aliases must be rejected"
    );
    assert!(
        decode_user_yaml(b"schema_version: 1\nconfig:\n  panel:\n    height: !secret 32\n")
            .is_err(),
        "custom tags must be rejected"
    );
    assert!(
        decode_user_yaml(b"schema_version: 1\nconfig: [").is_err(),
        "truncated documents must be rejected"
    );

    let oversized = vec![b'x'; MAX_USER_FILE_BYTES + 1];
    assert!(
        decode_user_yaml(&oversized).is_err(),
        "oversized files must be rejected"
    );

    let mut deep = String::from("schema_version: 1\nconfig:\n  panel:\n    extra: ");
    for _ in 0..MAX_USER_FILE_DEPTH + 8 {
        deep.push('[');
    }
    deep.push('1');
    for _ in 0..MAX_USER_FILE_DEPTH + 8 {
        deep.push(']');
    }
    deep.push('\n');
    assert!(
        decode_user_yaml(deep.as_bytes()).is_err(),
        "excessive nesting must be rejected"
    );
}

#[test]
fn atomic_write_keeps_old_file_and_cleans_stale_temp() {
    let root = TestRoot::new("atomic");
    let schema = panel_schema(1, 32);
    root.write_schema(&root.system_dir(), &schema);
    root.write_overrides(&overrides_layer(40));
    let old_bytes = fs::read(root.paths().overrides()).expect("old overrides are readable");

    let stale = root.state_dir().join(".overrides.json.tmp-stale");
    fs::write(&stale, b"partial").expect("stale temp file is written");

    let mut store = ConfigStore::open(root.paths()).expect("store opens").0;
    assert!(!stale.exists(), "startup removes stale temp files");

    let result = store
        .set(
            path("config.panel.height"),
            Value::Integer(48),
            MutationOptions::default(),
            Instant::now(),
        )
        .expect("mutation applies");
    assert_eq!(
        fs::read(root.paths().overrides()).expect("overrides are readable"),
        old_bytes,
        "an unflushed mutation does not replace the file"
    );

    store.flush(Instant::now()).expect("flush succeeds");
    let bytes = fs::read(root.paths().overrides()).expect("overrides are readable");
    assert_eq!(
        decode_overrides(&bytes)
            .expect("overrides decode")
            .get(&path("config.panel.height")),
        Some(&Value::Integer(48))
    );
    assert_eq!(
        fs::metadata(root.paths().overrides())
            .expect("overrides metadata")
            .permissions()
            .mode()
            & 0o777,
        0o600
    );
    assert!(temporary_files(&root.state_dir()).is_empty());
    assert_eq!(store.write_count(), 1);
    assert!(!result.durable);
    assert_eq!(store.durable_revision(), result.revision);
}

#[test]
fn mutations_are_applied_before_they_are_durable() {
    let root = TestRoot::new("applied-before-durable");
    let schema = panel_schema(1, 32);
    root.write_schema(&root.system_dir(), &schema);

    let mut store = ConfigStore::open(root.paths()).expect("store opens").0;
    let now = Instant::now();
    let result = store
        .set(
            path("config.panel.height"),
            Value::Integer(48),
            MutationOptions::default(),
            now,
        )
        .expect("mutation applies");

    assert!(!result.durable);
    assert_eq!(store.durable_revision(), result.revision - 1);
    assert_eq!(
        store.engine().get(&path("config.panel.height")),
        Some(&Value::Integer(48))
    );
    assert!(!root.paths().overrides().exists());
    assert!(store.is_dirty());

    let durable = store
        .flush(now + Duration::from_millis(1))
        .expect("flush succeeds");
    assert_eq!(durable, result.revision);
    assert_eq!(store.durable_revision(), result.revision);
    assert!(!store.is_dirty());
    let events = store.take_persisted_events();
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].instance_id, store.engine().instance_id());
    assert_eq!(events[0].durable_revision, result.revision);
    assert!(store.take_persisted_events().is_empty());

    let no_op = store
        .set(
            path("config.panel.height"),
            Value::Integer(48),
            MutationOptions::default(),
            now + Duration::from_millis(2),
        )
        .expect("no-op mutation succeeds");
    assert!(no_op.events.is_empty());
    assert!(no_op.durable);
    assert_eq!(store.write_count(), 1);

    let waited = store
        .set(
            path("config.panel.height"),
            Value::Integer(56),
            MutationOptions {
                wait_durable: true,
                ..MutationOptions::default()
            },
            now + Duration::from_millis(3),
        )
        .expect("wait_durable mutation succeeds");
    assert!(waited.durable);
    assert_eq!(store.durable_revision(), waited.revision);
    assert_eq!(store.write_count(), 2);
}

#[test]
fn coalescing_writes_latest_bytes_and_skips_unchanged_writes() {
    let root = TestRoot::new("coalescing");
    let schema = panel_schema(1, 32);
    root.write_schema(&root.system_dir(), &schema);
    root.write_overrides(&overrides_layer(40));

    let mut store = ConfigStore::open(root.paths()).expect("store opens").0;
    let base = Instant::now();
    store
        .set(
            path("config.panel.height"),
            Value::Integer(48),
            MutationOptions::default(),
            base,
        )
        .expect("first mutation applies");
    store
        .set(
            path("config.panel.height"),
            Value::Integer(64),
            MutationOptions::default(),
            base + Duration::from_millis(100),
        )
        .expect("second mutation applies");

    store
        .tick(base + Duration::from_millis(100) + PERSISTENCE_DEBOUNCE - Duration::from_millis(1))
        .expect("tick before debounce succeeds");
    assert_eq!(store.write_count(), 0);

    store
        .tick(base + Duration::from_millis(100) + PERSISTENCE_DEBOUNCE)
        .expect("tick at debounce succeeds");
    assert_eq!(store.write_count(), 1);
    let bytes = fs::read(root.paths().overrides()).expect("overrides are readable");
    assert_eq!(
        decode_overrides(&bytes)
            .expect("overrides decode")
            .get(&path("config.panel.height")),
        Some(&Value::Integer(64))
    );

    let later = base + Duration::from_secs(10);
    store
        .set(
            path("config.panel.height"),
            Value::Integer(48),
            MutationOptions::default(),
            later,
        )
        .expect("third mutation applies");
    store
        .set(
            path("config.panel.height"),
            Value::Integer(64),
            MutationOptions::default(),
            later + Duration::from_millis(1),
        )
        .expect("fourth mutation applies");
    store
        .tick(later + Duration::from_millis(1) + PERSISTENCE_DEBOUNCE)
        .expect("tick succeeds");
    assert_eq!(store.write_count(), 1, "unchanged bytes are not rewritten");
    assert_eq!(store.skipped_write_count(), 1);
    assert_eq!(store.durable_revision(), store.engine().revision());
    drop(store);

    let max_root = TestRoot::new("maximum-wait");
    max_root.write_schema(&max_root.system_dir(), &panel_schema(1, 32));
    let mut max_store = ConfigStore::open(max_root.paths()).expect("store opens").0;
    let start = Instant::now();
    for (offset, value) in [
        (0, 40),
        (1000, 41),
        (2000, 42),
        (3000, 43),
        (4000, 44),
        (4800, 45),
    ] {
        max_store
            .set(
                path("config.panel.height"),
                Value::Integer(value),
                MutationOptions::default(),
                start + Duration::from_millis(offset),
            )
            .expect("mutation applies");
    }
    max_store
        .tick(start + Duration::from_millis(4900))
        .expect("tick before maximum wait succeeds");
    assert_eq!(max_store.write_count(), 0);
    max_store
        .tick(start + Duration::from_millis(5000))
        .expect("tick at maximum wait succeeds");
    assert_eq!(max_store.write_count(), 1);
    assert_eq!(max_store.durable_revision(), max_store.engine().revision());
}

#[test]
fn flush_bypasses_debounce_and_reports_durable_revision() {
    let root = TestRoot::new("flush");
    let schema = panel_schema(1, 32);
    root.write_schema(&root.system_dir(), &schema);

    let mut store = ConfigStore::open(root.paths()).expect("store opens").0;
    let now = Instant::now();
    let result = store
        .set(
            path("config.panel.height"),
            Value::Integer(48),
            MutationOptions::default(),
            now,
        )
        .expect("mutation applies");
    assert!(store.is_dirty());

    let durable = store
        .flush(now + Duration::from_millis(1))
        .expect("flush succeeds");
    assert_eq!(durable, result.revision);
    assert_eq!(store.durable_revision(), result.revision);
    assert!(root.paths().overrides().exists());
    assert_eq!(store.write_count(), 1);

    assert_eq!(
        store
            .flush(now + Duration::from_millis(2))
            .expect("second flush succeeds"),
        result.revision
    );
    assert_eq!(store.write_count(), 1);
    assert_eq!(store.take_persisted_events().len(), 1);
}

#[test]
fn failed_persistence_retries_with_backoff() {
    let root = TestRoot::new("retry");
    let schema = panel_schema(1, 32);
    root.write_schema(&root.system_dir(), &schema);

    let mut store = ConfigStore::open(root.paths()).expect("store opens").0;
    let now = Instant::now();
    let result = store
        .set(
            path("config.panel.height"),
            Value::Integer(48),
            MutationOptions::default(),
            now,
        )
        .expect("mutation applies");

    let state_dir = root.state_dir();
    fs::remove_dir_all(&state_dir).expect("state directory can be removed");
    fs::write(&state_dir, b"not a directory").expect("state path becomes a file");

    let error = store
        .flush(now)
        .expect_err("flush fails while state path is a file");
    assert_eq!(error.code, ErrorCode::PersistenceFailed);
    assert!(store.is_dirty());
    assert_eq!(store.durable_revision(), result.revision - 1);
    assert_eq!(store.persistence_status(), PersistenceStatus::Retrying);

    store
        .tick(now + Duration::from_millis(500))
        .expect("tick before first retry succeeds");
    let error = store
        .tick(now + Duration::from_secs(1))
        .expect_err("first retry fails");
    assert_eq!(error.code, ErrorCode::PersistenceFailed);
    store
        .tick(now + Duration::from_secs(2))
        .expect("tick before second retry succeeds");
    assert_eq!(store.persistence_status(), PersistenceStatus::Retrying);

    fs::remove_file(&state_dir).expect("state file can be removed");
    fs::create_dir_all(state_dir.join("schemas.d")).expect("state directory is restored");
    store
        .tick(now + Duration::from_secs(3))
        .expect("second retry succeeds");

    assert!(!store.is_dirty());
    assert_eq!(store.durable_revision(), result.revision);
    assert_eq!(store.persistence_status(), PersistenceStatus::Healthy);
    assert!(store.last_error().is_none());
}

#[test]
fn recovery_loads_schemas_overrides_and_yaml_in_order() {
    let root = TestRoot::new("recovery");
    root.write_schema(&root.system_dir(), &panel_schema(1, 32));
    root.write_schema(&root.system_dir(), &osd_schema());
    root.write_schema(
        &root.state_dir().join("schemas.d"),
        &panel_schema_with_enabled(2, 36),
    );

    let invalid_schema = root.state_dir().join("schemas.d/config.broken.json");
    fs::create_dir_all(invalid_schema.parent().expect("schema parent")).expect("schema directory");
    fs::write(&invalid_schema, b"{invalid").expect("invalid schema is written");

    let osd_path = path("config.osd.duration");
    let invalid_override = path("config.panel.height");
    root.write_overrides(&ConfigMap::from_entries([
        (osd_path.clone(), Value::Integer(1500)),
        (invalid_override.clone(), Value::String("bad".to_string())),
    ]));
    root.write_user_yaml(
        "schema_version: 1\nconfig:\n  panel:\n    height: 40\n  osd:\n    duration: 1300\n",
    );

    let (store, report) = ConfigStore::open(root.paths()).expect("store opens");
    assert_eq!(report.invalid_schemas, vec![invalid_schema.clone()]);
    assert!(invalid_schema.exists(), "invalid schema is never deleted");
    assert!(report.unsupported_schemas.is_empty());
    assert!(report.config_errors.is_empty());
    assert_eq!(report.dropped_overrides, vec![invalid_override]);
    assert_eq!(report.quarantined_overrides, None);

    let panel = Namespace::parse("config.panel").expect("panel namespace");
    let osd = Namespace::parse("config.osd").expect("osd namespace");
    assert_eq!(
        store.engine().status(&panel),
        theos_sessiond::registry::NamespaceStatus::Inactive
    );
    assert_eq!(
        store.engine().status(&osd),
        theos_sessiond::registry::NamespaceStatus::Inactive
    );
    assert_eq!(
        store.engine().get(&path("config.panel.height")),
        Some(&Value::Integer(40))
    );
    assert_eq!(
        store.engine().get(&path("config.panel.enabled")),
        Some(&Value::Bool(true))
    );
    assert_eq!(store.engine().get(&osd_path), Some(&Value::Integer(1500)));
    assert!(store.engine().shadowed_paths().contains(&osd_path));
    assert_eq!(store.durable_revision(), store.engine().revision());
    assert_eq!(store.write_count(), 0, "startup performs no writes");
    assert!(
        store
            .engine()
            .registry()
            .schema(&panel)
            .is_some_and(|schema| schema.schema.schema_version == 2)
    );
}

#[test]
fn corrupt_overrides_are_quarantined() {
    let root = TestRoot::new("corrupt");
    let schema = panel_schema(1, 32);
    root.write_schema(&root.system_dir(), &schema);
    let overrides = root.paths().overrides();
    fs::create_dir_all(root.state_dir()).expect("state directory is created");
    fs::write(&overrides, b"{not json").expect("corrupt overrides are written");

    let (store, report) = ConfigStore::open(root.paths()).expect("store opens");
    let quarantined = report
        .quarantined_overrides
        .expect("corrupt file is quarantined");
    assert!(
        quarantined
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| name.starts_with("overrides.json.corrupt-"))
    );
    assert!(quarantined.exists());
    assert_eq!(
        fs::read(&quarantined).expect("quarantine keeps bytes"),
        b"{not json"
    );
    assert!(!overrides.exists());
    assert!(store.engine().overrides_layer().is_empty());
    assert_eq!(
        store.engine().get(&path("config.panel.height")),
        Some(&Value::Integer(32))
    );
}

#[test]
fn applied_mutation_survives_failed_durability_wait() {
    let root = TestRoot::new("failed-wait");
    root.write_schema(&root.system_dir(), &panel_schema(1, 32));
    let overrides = root.paths().overrides();
    fs::create_dir_all(root.state_dir()).expect("state directory is created");
    fs::write(&overrides, br#"{"schema_version":2,"overrides":{}}"#)
        .expect("newer overrides are written");

    let (mut store, _) = ConfigStore::open(root.paths()).expect("store opens");
    let now = Instant::now();
    let options = MutationOptions {
        wait_durable: true,
        ..MutationOptions::default()
    };
    let applied = store
        .apply_set(
            path("config.panel.height"),
            Value::Integer(48),
            options,
            now,
        )
        .expect("mutation applies before persistence");
    assert_eq!(applied.events.len(), 1);

    let error = store
        .complete_mutation(applied, now, true)
        .expect_err("durability wait fails");
    assert_eq!(error.code, ErrorCode::UnsupportedProtocol);
    assert_eq!(
        store.engine().get(&path("config.panel.height")),
        Some(&Value::Integer(48)),
        "failed durability does not roll back the applied mutation"
    );
}

#[test]
fn newer_schema_version_disables_persistence() {
    let root = TestRoot::new("newer-version");
    let schema = panel_schema(1, 32);
    root.write_schema(&root.system_dir(), &schema);
    let overrides = root.paths().overrides();
    fs::create_dir_all(root.state_dir()).expect("state directory is created");
    fs::write(&overrides, br#"{"schema_version":2,"overrides":{}}"#)
        .expect("newer overrides are written");

    let (mut store, report) = ConfigStore::open(root.paths()).expect("store opens");
    assert!(report.unsupported_overrides);
    assert!(report.unsupported_schemas.is_empty());
    assert_eq!(store.persistence_status(), PersistenceStatus::Disabled);

    let result = store
        .set(
            path("config.panel.height"),
            Value::Integer(48),
            MutationOptions::default(),
            Instant::now(),
        )
        .expect("mutation applies");
    assert!(!result.durable);
    assert_eq!(
        store
            .flush(Instant::now())
            .expect_err("flush is refused")
            .code,
        ErrorCode::UnsupportedProtocol
    );
    assert_eq!(
        fs::read(&overrides).expect("overrides are unchanged"),
        br#"{"schema_version":2,"overrides":{}}"#
    );
}

#[test]
fn dormant_values_are_preserved_but_not_served() {
    let root = TestRoot::new("dormant");
    let dormant_path = path("extensions.org_theos_note.label");
    root.write_overrides(&ConfigMap::from_entries([(
        dormant_path.clone(),
        Value::String("kept".to_string()),
    )]));

    let (mut store, _report) = ConfigStore::open(root.paths()).expect("store opens");
    let namespace = Namespace::parse("extensions.org_theos_note").expect("extension namespace");
    assert_eq!(
        store.engine().status(&namespace),
        theos_sessiond::registry::NamespaceStatus::Dormant
    );
    assert_eq!(store.engine().get(&dormant_path), None);
    assert!(
        !store
            .engine()
            .snapshot()
            .iter()
            .any(|(key, _)| key == &dormant_path.as_str())
    );
    assert_eq!(
        store.engine().overrides_layer().get(&dormant_path),
        Some(&Value::String("kept".to_string()))
    );

    let owner = ProgramId::parse("org.theos.note").expect("note owner");
    let schema = Schema {
        schema_version: 1,
        namespace: namespace.clone(),
        owner: owner.clone(),
        custom: false,
        keys: BTreeMap::from([(
            "label".to_string(),
            KeyDefinition::new(ValueKind::String, Value::String(String::new())),
        )]),
        renames: BTreeMap::new(),
    };
    let registered = store
        .register_schema(
            &owner,
            schema,
            SchemaOrigin::Registered,
            true,
            Instant::now(),
        )
        .expect("schema registers");
    assert!(registered.durable);
    assert_eq!(
        store.engine().get(&dormant_path),
        Some(&Value::String("kept".to_string()))
    );
    assert!(
        root.state_dir()
            .join("schemas.d/extensions.org_theos_note.json")
            .exists()
    );
}

#[test]
fn foreign_override_edits_are_copied_aside() {
    let root = TestRoot::new("foreign");
    let schema = panel_schema(1, 32);
    root.write_schema(&root.system_dir(), &schema);
    root.write_overrides(&overrides_layer(40));

    let mut store = ConfigStore::open(root.paths()).expect("store opens").0;
    let foreign_bytes = encode_overrides(&overrides_layer(41)).expect("foreign overrides encode");
    fs::write(root.paths().overrides(), &foreign_bytes).expect("foreign edit is written");

    store
        .set(
            path("config.panel.height"),
            Value::Integer(48),
            MutationOptions::default(),
            Instant::now(),
        )
        .expect("mutation applies");
    store.flush(Instant::now()).expect("flush succeeds");

    assert_eq!(
        fs::read(root.state_dir().join("overrides.json.external")).expect("foreign copy exists"),
        foreign_bytes
    );
    let bytes = fs::read(root.paths().overrides()).expect("overrides are readable");
    assert_eq!(
        decode_overrides(&bytes)
            .expect("overrides decode")
            .get(&path("config.panel.height")),
        Some(&Value::Integer(48))
    );
    assert!(
        store
            .warnings()
            .iter()
            .any(|warning| warning.contains("foreign overrides were copied"))
    );
}

#[test]
fn restart_after_unpersisted_mutation_recovers_disk_state() {
    let root = TestRoot::new("restart");
    let schema = panel_schema(1, 32);
    root.write_schema(&root.system_dir(), &schema);
    root.write_overrides(&overrides_layer(40));
    let disk_bytes = fs::read(root.paths().overrides()).expect("overrides are readable");

    let mut first = ConfigStore::open(root.paths())
        .expect("first store opens")
        .0;
    let instance_id = first.engine().instance_id().to_string();
    let result = first
        .set(
            path("config.panel.height"),
            Value::Integer(48),
            MutationOptions::default(),
            Instant::now(),
        )
        .expect("mutation applies");
    assert!(!result.durable);
    drop(first);

    let (second, _report) = ConfigStore::open(root.paths()).expect("second store opens");
    assert_ne!(second.engine().instance_id(), instance_id);
    assert_eq!(
        second.engine().get(&path("config.panel.height")),
        Some(&Value::Integer(40))
    );
    assert_eq!(
        fs::read(root.paths().overrides()).expect("overrides are readable"),
        disk_bytes
    );
    assert_eq!(second.durable_revision(), second.engine().revision());
}

#[test]
fn schema_registration_writes_file_immediately() {
    let root = TestRoot::new("schema-registration");
    let (mut store, _report) = ConfigStore::open(root.paths()).expect("store opens");
    let schema = panel_schema(1, 32);
    let owner = schema.owner.clone();

    let result = store
        .register_schema(
            &owner,
            schema.clone(),
            SchemaOrigin::Registered,
            true,
            Instant::now(),
        )
        .expect("schema registers");
    assert_eq!(result.revision, Some(1));
    assert!(result.durable);
    assert!(!store.is_dirty());
    assert_eq!(store.write_count(), 1);
    assert_eq!(store.durable_revision(), 1);

    let file = root.state_dir().join("schemas.d/config.panel.json");
    let bytes = fs::read(&file).expect("schema file is written");
    assert_eq!(decode_schema(&bytes).expect("schema decodes"), schema);
    assert_eq!(
        fs::metadata(&file)
            .expect("schema metadata")
            .permissions()
            .mode()
            & 0o777,
        0o600
    );

    let identical = store
        .register_schema(
            &owner,
            schema,
            SchemaOrigin::Registered,
            true,
            Instant::now(),
        )
        .expect("identical registration succeeds");
    assert_eq!(identical.revision, None);
    assert!(identical.durable);
    assert_eq!(store.write_count(), 1);
}

#[test]
fn concurrent_mutations_coalesce_to_latest_state() {
    let root = TestRoot::new("rapid");
    let schema = panel_schema(1, 32);
    root.write_schema(&root.system_dir(), &schema);
    root.write_schema(&root.system_dir(), &osd_schema());

    let mut store = ConfigStore::open(root.paths()).expect("store opens").0;
    let base = Instant::now();
    let height = path("config.panel.height");
    let duration = path("config.osd.duration");

    let first = store
        .set_many(
            BTreeMap::from([
                (height.clone(), Value::Integer(48)),
                (duration.clone(), Value::Integer(1500)),
            ]),
            MutationOptions::default(),
            base,
        )
        .expect("batch applies");
    assert_eq!(first.events.len(), 2);

    store
        .set(
            height.clone(),
            Value::Integer(64),
            MutationOptions::default(),
            base + Duration::from_millis(10),
        )
        .expect("second mutation applies");
    store
        .set_many(
            BTreeMap::from([
                (height.clone(), Value::Integer(70)),
                (duration.clone(), Value::Integer(1600)),
            ]),
            MutationOptions::default(),
            base + Duration::from_millis(20),
        )
        .expect("third batch applies");

    store
        .tick(base + Duration::from_millis(20) + PERSISTENCE_DEBOUNCE)
        .expect("tick persists latest state");
    assert_eq!(store.write_count(), 1);
    assert_eq!(store.engine().get(&height), Some(&Value::Integer(70)));
    assert_eq!(store.engine().get(&duration), Some(&Value::Integer(1600)));
    assert_eq!(store.durable_revision(), store.engine().revision());

    let bytes = fs::read(root.paths().overrides()).expect("overrides are readable");
    assert_eq!(
        decode_overrides(&bytes).expect("overrides decode"),
        *store.engine().overrides_layer()
    );
    assert_eq!(store.take_persisted_events().len(), 1);
}

#[test]
fn registered_schema_survives_restart_without_owner_presence() {
    let root = TestRoot::new("schema-restart");
    let schema = panel_schema(1, 32);
    let owner = schema.owner.clone();
    let namespace = schema.namespace.clone();
    let height = path("config.panel.height");

    let mut store = ConfigStore::open(root.paths()).expect("store opens").0;
    store
        .register_schema(
            &owner,
            schema.clone(),
            SchemaOrigin::Registered,
            true,
            Instant::now(),
        )
        .expect("schema registers");
    let applied = store
        .set(
            height.clone(),
            Value::Integer(48),
            MutationOptions {
                wait_durable: true,
                ..MutationOptions::default()
            },
            Instant::now(),
        )
        .expect("mutation applies");
    assert!(applied.durable);
    drop(store);

    let (reloaded, report) = ConfigStore::open(root.paths()).expect("store reloads");
    assert!(report.invalid_schemas.is_empty());
    assert_eq!(
        reloaded.engine().status(&namespace),
        theos_sessiond::registry::NamespaceStatus::Inactive
    );
    assert_eq!(reloaded.engine().get(&height), Some(&Value::Integer(48)));
    assert_eq!(
        reloaded
            .engine()
            .registry()
            .schema(&namespace)
            .expect("schema loaded")
            .schema,
        schema
    );
}

#[test]
fn corrupt_schema_keeps_namespace_dormant_and_values_preserved() {
    let root = TestRoot::new("schema-corrupt");
    let namespace = Namespace::parse("config.panel").expect("valid namespace");
    let height = path("config.panel.height");
    root.write_overrides(&ConfigMap::from_entries([(
        height.clone(),
        Value::Integer(48),
    )]));

    let schema_dir = root.state_dir().join("schemas.d");
    fs::create_dir_all(&schema_dir).expect("schema directory exists");
    fs::write(schema_dir.join("config.panel.json"), b"{").expect("corrupt schema");

    let (mut store, report) = ConfigStore::open(root.paths()).expect("store opens");
    assert_eq!(report.invalid_schemas.len(), 1);
    assert_eq!(
        store.engine().status(&namespace),
        theos_sessiond::registry::NamespaceStatus::Dormant
    );
    assert_eq!(store.engine().get(&height), None);
    assert_eq!(
        store.engine().overrides_layer().get(&height),
        Some(&Value::Integer(48))
    );

    let schema = panel_schema(1, 32);
    let owner = schema.owner.clone();
    store
        .register_schema(
            &owner,
            schema,
            SchemaOrigin::Registered,
            true,
            Instant::now(),
        )
        .expect("valid schema replaces dormant state");
    assert_eq!(
        store.engine().status(&namespace),
        theos_sessiond::registry::NamespaceStatus::Active
    );
    assert_eq!(store.engine().get(&height), Some(&Value::Integer(48)));
}
