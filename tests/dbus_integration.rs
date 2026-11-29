use std::collections::BTreeMap;
use std::fs;
use std::num::NonZeroUsize;
use std::path::PathBuf;
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use futures_util::{FutureExt, StreamExt};
use theos_sessiond::dbus::{
    CONFIG_INTERFACE, OBJECT_PATH, SERVICE_NAME, WireMap, schema_to_wire, value_from_variant,
};
use theos_sessiond::error::{ConfigError, ErrorCode};
use theos_sessiond::layer::ConfigMap;
use theos_sessiond::path::ConfigPath;
use theos_sessiond::persistence::StorePaths;
use theos_sessiond::registry::ProgramId;
use theos_sessiond::schema::{Constraints, KeyDefinition, Schema, ValueKind};
use theos_sessiond::serialization::{encode_overrides, encode_schema};
use theos_sessiond::value::Value;
use theos_sessiond::{Namespace, SessionDaemon, SessionError};
use zbus::connection::Builder as ConnectionBuilder;
use zbus::fdo;
use zbus::message::Type;
use zbus::names::{BusName, WellKnownName};
use zbus::{Connection, MatchRule, MessageStream, OwnedVariant, Variant};

static NEXT_ID: AtomicU64 = AtomicU64::new(0);

struct PrivateBus {
    address: String,
    pid: u32,
}

impl PrivateBus {
    fn start() -> Self {
        let output = Command::new("dbus-daemon")
            .args(["--session", "--fork", "--print-address=1", "--print-pid=1"])
            .output()
            .expect("dbus-daemon must be installed for D-Bus integration tests");
        assert!(
            output.status.success(),
            "dbus-daemon failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let stdout = String::from_utf8(output.stdout).expect("dbus-daemon output is UTF-8");
        let mut lines = stdout.lines();
        let address = lines.next().expect("dbus-daemon prints an address");
        let pid = lines
            .next()
            .expect("dbus-daemon prints a pid")
            .trim()
            .parse::<u32>()
            .expect("valid pid");
        Self {
            address: address.to_string(),
            pid,
        }
    }

    fn connect_blocking(&self) -> Connection {
        zbus::block_on(ConnectionBuilder::address(self.address.as_str()).build())
            .expect("client can connect to the private bus")
    }

    async fn connect(&self) -> Connection {
        ConnectionBuilder::address(self.address.as_str())
            .build()
            .await
            .expect("client can connect to the private bus")
    }
}

impl Drop for PrivateBus {
    fn drop(&mut self) {
        let _ = Command::new("kill").arg(self.pid.to_string()).status();
    }
}

struct TestService {
    bus: PrivateBus,
    connection: Connection,
    daemon: Arc<SessionDaemon>,
    root: PathBuf,
    // Held alive so requested program names remain owned for the test.
    program_connections: Vec<Connection>,
}

impl TestService {
    fn start(config_yaml: Option<&str>) -> Self {
        Self::build(config_yaml, None, &[], &[])
    }

    fn start_with_files(config_yaml: Option<&str>, overrides_json: Option<&str>) -> Self {
        Self::build(config_yaml, overrides_json, &[], &[])
    }

    /// Starts a daemon with schemas and program names already present on the bus.
    fn start_with_lifecycle(schemas: &[Schema], program_names: &[&str]) -> Self {
        Self::build(None, None, schemas, program_names)
    }

    /// Starts a daemon with persisted files and program names already on the bus.
    fn start_with_program_files(overrides_json: &str, program_names: &[&str]) -> Self {
        Self::build(None, Some(overrides_json), &[], program_names)
    }

    fn build(
        config_yaml: Option<&str>,
        overrides_json: Option<&str>,
        system_schemas: &[Schema],
        program_names: &[&str],
    ) -> Self {
        let bus = PrivateBus::start();
        let root = std::env::temp_dir().join(format!(
            "theos-dbus-{}-{}",
            std::process::id(),
            NEXT_ID.fetch_add(1, Ordering::Relaxed)
        ));
        let config_dir = root.join("config");
        let state_dir = root.join("state");
        let system_dir = root.join("system-schemas");
        fs::create_dir_all(&config_dir).expect("create config dir");
        fs::create_dir_all(&state_dir).expect("create state dir");
        fs::create_dir_all(&system_dir).expect("create system schema dir");
        if let Some(contents) = config_yaml {
            fs::write(config_dir.join("config.yaml"), contents).expect("write config.yaml");
        }
        if let Some(contents) = overrides_json {
            fs::write(state_dir.join("overrides.json"), contents).expect("write overrides.json");
        }
        for schema in system_schemas {
            fs::write(
                system_dir.join(format!("{}.json", schema.namespace.as_str())),
                encode_schema(schema).expect("schema encodes"),
            )
            .expect("write system schema");
        }
        let paths = StorePaths::new(config_dir, state_dir).with_system_schema_dir(&system_dir);

        let mut program_connections = Vec::new();
        for name in program_names {
            let connection = bus.connect_blocking();
            zbus::block_on(async {
                let proxy = fdo::DBusProxy::new(&connection).await.expect("DBus proxy");
                proxy
                    .request_name(
                        WellKnownName::try_from(*name).expect("valid program name"),
                        fdo::RequestNameFlags::default(),
                    )
                    .await
                    .expect("program owns its name");
            });
            program_connections.push(connection);
        }

        let daemon_connection = bus.connect_blocking();
        let daemon = Arc::new(
            SessionDaemon::start(daemon_connection, paths).expect("daemon starts on private bus"),
        );
        let runner = Arc::clone(&daemon);
        std::thread::spawn(move || runner.run());

        let connection = bus.connect_blocking();
        let name = BusName::try_from(SERVICE_NAME).expect("valid service name");
        let proxy = zbus::block_on(fdo::DBusProxy::new(&connection)).expect("DBus proxy");
        let mut owner = false;
        for _ in 0..100 {
            owner = zbus::block_on(proxy.name_has_owner(name.clone())).unwrap_or(false);
            if owner {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(owner, "service acquired its bus name");

        Self {
            bus,
            connection,
            daemon,
            root,
            program_connections,
        }
    }

    fn paths(&self) -> StorePaths {
        StorePaths::new(self.root.join("config"), self.root.join("state"))
            .with_system_schema_dir(self.root.join("system-schemas"))
    }
}

impl Drop for TestService {
    fn drop(&mut self) {
        self.daemon.shutdown();
        let _ = fs::remove_dir_all(&self.root);
    }
}

async fn call<T, B>(
    connection: &Connection,
    interface: Option<&str>,
    method: &str,
    body: &B,
) -> Result<T, zbus::Error>
where
    T: serde::de::DeserializeOwned + zbus::DynamicType + zbus::wire::Type,
    B: serde::Serialize + zbus::DynamicType,
{
    let message = connection
        .call_method(Some(SERVICE_NAME), OBJECT_PATH, interface, method, body)
        .await?;
    message.body().deserialize::<T>()
}

async fn call_manager<T, B>(
    connection: &Connection,
    method: &str,
    body: &B,
) -> Result<T, zbus::Error>
where
    T: serde::de::DeserializeOwned + zbus::DynamicType + zbus::wire::Type,
    B: serde::Serialize + zbus::DynamicType,
{
    call(connection, Some("org.theos.Session1.Manager"), method, body).await
}

async fn call_config<T, B>(
    connection: &Connection,
    method: &str,
    body: &B,
) -> Result<T, zbus::Error>
where
    T: serde::de::DeserializeOwned + zbus::DynamicType + zbus::wire::Type,
    B: serde::Serialize + zbus::DynamicType,
{
    call(connection, Some(CONFIG_INTERFACE), method, body).await
}

async fn call_registry<T, B>(
    connection: &Connection,
    method: &str,
    body: &B,
) -> Result<T, zbus::Error>
where
    T: serde::de::DeserializeOwned + zbus::DynamicType + zbus::wire::Type,
    B: serde::Serialize + zbus::DynamicType,
{
    call(
        connection,
        Some("org.theos.Session1.Registry"),
        method,
        body,
    )
    .await
}

fn error_name(error: &zbus::Error) -> String {
    match error {
        zbus::Error::MethodError(name, _, _) => name.to_string(),
        other => other.to_string(),
    }
}

fn program_name() -> WellKnownName<'static> {
    WellKnownName::try_from("org.theos.panel").expect("valid well-known name")
}

fn bool_option(value: bool) -> OwnedVariant {
    OwnedVariant::try_from(Variant::Bool(value)).expect("bool variant")
}

fn u64_option(value: u64) -> OwnedVariant {
    OwnedVariant::try_from(Variant::U64(value)).expect("u64 variant")
}

fn options(entries: impl IntoIterator<Item = (&'static str, OwnedVariant)>) -> WireMap {
    entries
        .into_iter()
        .map(|(key, value)| (key.to_string(), value))
        .collect()
}

fn i64_value(value: i64) -> OwnedVariant {
    OwnedVariant::try_from(Variant::I64(value)).expect("i64 variant")
}

fn panel_schema() -> Schema {
    Schema {
        schema_version: 1,
        namespace: Namespace::parse("config.panel").expect("valid namespace"),
        owner: ProgramId::parse("org.theos.panel").expect("valid program"),
        custom: true,
        keys: BTreeMap::from([(
            "height".to_string(),
            KeyDefinition {
                kind: ValueKind::Int,
                default: Value::Integer(32),
                writable: true,
                description: None,
                constraints: Constraints {
                    min_int: Some(1),
                    max_int: Some(200),
                    ..Constraints::default()
                },
                children: BTreeMap::new(),
            },
        )]),
        renames: BTreeMap::new(),
    }
}

fn panel_schema_v2() -> Schema {
    let mut schema = panel_schema();
    schema.schema_version = 2;
    schema.keys.insert(
        "position".to_string(),
        KeyDefinition {
            kind: ValueKind::String,
            default: Value::String("top".to_string()),
            writable: true,
            description: None,
            constraints: Constraints::default(),
            children: BTreeMap::new(),
        },
    );
    schema
}

fn strict_schema() -> Schema {
    Schema {
        schema_version: 1,
        namespace: Namespace::parse("config.strict").expect("valid namespace"),
        owner: ProgramId::parse("org.theos.strict").expect("valid program"),
        custom: false,
        keys: BTreeMap::from([(
            "height".to_string(),
            KeyDefinition {
                kind: ValueKind::Int,
                default: Value::Integer(32),
                writable: true,
                description: None,
                constraints: Constraints {
                    min_int: Some(1),
                    max_int: Some(200),
                    ..Constraints::default()
                },
                children: BTreeMap::new(),
            },
        )]),
        renames: BTreeMap::new(),
    }
}

async fn register_panel(connection: &Connection) -> u64 {
    let proxy = fdo::DBusProxy::new(connection)
        .await
        .expect("DBus proxy for registration");
    proxy
        .request_name(program_name(), fdo::RequestNameFlags::default())
        .await
        .expect("program owns its well-known name");
    let schema = schema_to_wire(&panel_schema()).expect("schema converts to a{sv}");
    call_registry::<u64, _>(
        connection,
        "Register",
        &("org.theos.panel", "config.panel", schema),
    )
    .await
    .expect("Register succeeds")
}

async fn register_strict(connection: &Connection) -> u64 {
    let proxy = fdo::DBusProxy::new(connection)
        .await
        .expect("DBus proxy for strict registration");
    proxy
        .request_name(
            WellKnownName::try_from("org.theos.strict").expect("valid well-known name"),
            fdo::RequestNameFlags::default(),
        )
        .await
        .expect("strict program owns its well-known name");
    let schema = schema_to_wire(&strict_schema()).expect("schema converts to a{sv}");
    call_registry::<u64, _>(
        connection,
        "Register",
        &("org.theos.strict", "config.strict", schema),
    )
    .await
    .expect("Register succeeds")
}

async fn signal_stream(connection: &Connection, member: &str) -> MessageStream {
    let rule = MatchRule::builder()
        .msg_type(Type::Signal)
        .sender(SERVICE_NAME)
        .path(OBJECT_PATH)
        .interface(CONFIG_INTERFACE)
        .member(member)
        .build()
        .expect("valid signal match rule");
    let capacity = NonZeroUsize::new(32).expect("nonzero capacity");
    MessageStream::for_match_rule(rule, connection, Some(capacity))
        .await
        .expect("signal stream")
}

async fn namespace_status(connection: &Connection, namespace: &str) -> Option<String> {
    let (_, _, _, data) = snapshot_data(connection, vec!["meta".to_string()]).await;
    let variant = data
        .get("meta.namespaces")
        .expect("namespace metadata exists");
    let Value::Object(namespaces) = value_from_variant(variant).expect("metadata value") else {
        panic!("meta.namespaces is an object");
    };
    let Value::Object(entry) = namespaces.get(namespace).expect("known namespace") else {
        panic!("namespace entry is an object");
    };
    let Some(Value::String(status)) = entry.get("status") else {
        panic!("namespace status is a string");
    };
    Some(status.clone())
}

type ChangedSignal = (String, String, u64, u64, String, WireMap, Vec<String>);

async fn next_changed(stream: &mut MessageStream) -> ChangedSignal {
    let message = stream
        .next()
        .await
        .expect("ConfigChanged signal arrives")
        .expect("signal message is valid");
    message
        .body()
        .deserialize::<ChangedSignal>()
        .expect("signal body")
}

async fn snapshot_data(
    connection: &Connection,
    namespaces: Vec<String>,
) -> (String, u64, BTreeMap<String, u64>, WireMap) {
    call_manager(connection, "GetSnapshot", &(namespaces,))
        .await
        .expect("GetSnapshot succeeds")
}

#[test]
fn protocol_shape_matches_architecture() {
    let service = TestService::start(None);
    zbus::block_on(async {
        let xml: String = call(
            &service.connection,
            Some("org.freedesktop.DBus.Introspectable"),
            "Introspect",
            &(),
        )
        .await
        .expect("introspection succeeds");

        for interface in [
            "org.theos.Session1.Manager",
            CONFIG_INTERFACE,
            "org.theos.Session1.Registry",
        ] {
            assert!(xml.contains(interface), "{interface} is introspectable");
        }
        for method in [
            "GetSnapshot",
            "Get",
            "GetSchema",
            "GetLayers",
            "Set",
            "SetMany",
            "Reset",
            "Reload",
            "Flush",
            "Register",
            "Unregister",
        ] {
            assert!(
                xml.contains(&format!("name=\"{method}\"")),
                "{method} exists"
            );
        }
        for signal in [
            "ConfigChanged",
            "Persisted",
            "ConfigReloaded",
            "ConfigReloadFailed",
        ] {
            assert!(
                xml.contains(&format!("name=\"{signal}\"")),
                "{signal} exists"
            );
        }
        assert!(xml.contains("type=\"as\""), "array of strings is native");
        assert!(
            xml.contains("type=\"a{sv}\""),
            "string-variant maps are native"
        );
        assert!(xml.contains("type=\"a{st}\""), "revision map is native");
        assert!(xml.contains("type=\"v\""), "values are variants");
        assert!(xml.contains("type=\"t\""), "revisions are u64");
    });
}

#[test]
fn snapshot_and_read_methods_return_native_values() {
    let service = TestService::start(None);
    zbus::block_on(async {
        register_panel(&service.connection).await;
        let (revision, durable) = call_config::<(u64, bool), _>(
            &service.connection,
            "Set",
            &("config.panel.height", i64_value(48), WireMap::new()),
        )
        .await
        .expect("Set succeeds");
        assert!(revision > 0);
        assert!(!durable);

        let (get_revision, variant) = call_manager::<(u64, OwnedVariant), _>(
            &service.connection,
            "Get",
            &("config.panel.height",),
        )
        .await
        .expect("Get succeeds");
        assert_eq!(get_revision, revision);
        assert_eq!(
            value_from_variant(&variant).expect("native value"),
            Value::Integer(48)
        );

        let schema: WireMap = call_manager(&service.connection, "GetSchema", &("config.panel",))
            .await
            .expect("GetSchema succeeds");
        assert_eq!(
            schema.get("custom").and_then(|v| bool::try_from(v).ok()),
            Some(true)
        );

        let layers: WireMap =
            call_manager(&service.connection, "GetLayers", &("config.panel.height",))
                .await
                .expect("GetLayers succeeds");
        assert!(layers.contains_key("default"));
        assert!(layers.contains_key("user"));
        assert!(layers.contains_key("override"));

        let (instance_id, global, revisions, data) =
            snapshot_data(&service.connection, vec!["config.panel".to_string()]).await;
        assert!(!instance_id.is_empty());
        assert!(global >= revision);
        assert_eq!(revisions.get("config.panel"), Some(&revision));
        assert_eq!(
            data.get("config.panel.height")
                .and_then(|v| i64::try_from(v).ok()),
            Some(48)
        );
        assert!(!data.contains_key("meta.protocol_version"));

        let (_, _, _, meta) = snapshot_data(&service.connection, vec!["meta".to_string()]).await;
        assert!(meta.contains_key("meta.instance_id"));
        assert!(meta.contains_key("meta.namespaces"));
        assert!(meta.contains_key("meta.persistence"));
    });
}

#[test]
fn mutations_are_thin_delegates_with_ordered_signals() {
    let service = TestService::start(Some(
        "schema_version: 1\nconfig:\n  panel:\n    height: 40\n",
    ));
    zbus::block_on(async {
        register_panel(&service.connection).await;
        let mut changes = signal_stream(&service.connection, "ConfigChanged").await;
        let mut reloaded = signal_stream(&service.connection, "ConfigReloaded").await;
        let mut reload_failed = signal_stream(&service.connection, "ConfigReloadFailed").await;
        let (_, _, baseline, _) =
            snapshot_data(&service.connection, vec!["config.panel".to_string()]).await;
        let baseline_revision = baseline
            .get("config.panel")
            .copied()
            .expect("registered namespace revision");

        let first = call_config::<(u64, bool), _>(
            &service.connection,
            "Set",
            &(
                "config.panel.height",
                i64_value(48),
                options([("wait_durable", bool_option(true))]),
            ),
        )
        .await
        .expect("Set succeeds");
        assert!(first.1, "wait_durable reports durability");

        let signal = next_changed(&mut changes).await;
        assert_eq!(signal.0, "config.panel");
        assert_eq!(signal.2, baseline_revision);
        assert_eq!(signal.3, first.0);
        assert_eq!(signal.4, "set");
        assert_eq!(
            signal
                .5
                .get("config.panel.height")
                .and_then(|v| i64::try_from(v).ok()),
            Some(48)
        );

        let no_op = call_config::<(u64, bool), _>(
            &service.connection,
            "Set",
            &("config.panel.height", i64_value(48), WireMap::new()),
        )
        .await
        .expect("no-op Set succeeds");
        assert_eq!(no_op.0, first.0);
        assert!(
            changes.next().now_or_never().is_none(),
            "no-op mutation emits no signal"
        );

        let batch = WireMap::from([
            ("config.panel.height".to_string(), i64_value(60)),
            ("config.panel.extra".to_string(), i64_value(7)),
        ]);
        let many = call_config::<(u64, bool), _>(
            &service.connection,
            "SetMany",
            &(batch, options([("expected_revision", u64_option(first.0))])),
        )
        .await
        .expect("SetMany succeeds");
        let batch_signal = next_changed(&mut changes).await;
        assert_eq!(batch_signal.3, many.0);
        assert_eq!(batch_signal.4, "set");
        assert_eq!(batch_signal.5.len(), 2);

        let reset = call_config::<(u64, bool), _>(
            &service.connection,
            "Reset",
            &("config.panel.extra", WireMap::new()),
        )
        .await
        .expect("Reset succeeds");
        assert!(reset.0 > many.0);
        let reset_signal = next_changed(&mut changes).await;
        assert_eq!(reset_signal.4, "reset");
        assert_eq!(reset_signal.6, vec!["config.panel.extra".to_string()]);

        call_config::<(), _>(&service.connection, "Reload", &())
            .await
            .expect("Reload succeeds");
        let message = reloaded
            .next()
            .await
            .expect("ConfigReloaded signal arrives")
            .expect("valid message");
        let (revision, namespaces, shadowed): (u64, Vec<String>, Vec<String>) =
            message.body().deserialize().expect("reload signal body");
        assert!(namespaces.contains(&"config.panel".to_string()));
        assert_eq!(shadowed, vec!["config.panel.height".to_string()]);
        assert!(revision > 0);

        fs::write(
            service.paths().user_config(),
            "schema_version: 1\nconfig:\n  panel:\n    height: [not-an-int]\n",
        )
        .expect("write invalid config.yaml");
        let error = call_config::<(), _>(&service.connection, "Reload", &())
            .await
            .expect_err("invalid reload fails");
        assert_eq!(error_name(&error), "org.theos.Session1.Error.RELOAD_FAILED");
        let message = reload_failed
            .next()
            .await
            .expect("ConfigReloadFailed signal arrives")
            .expect("valid message");
        let (code, _): (String, String) = message.body().deserialize().expect("failure body");
        assert_eq!(code, "RELOAD_FAILED");
    });
}

#[test]
fn reload_commits_user_and_system_changes_in_one_revision() {
    let service = TestService::start(Some(
        "schema_version: 1\nconfig:\n  panel:\n    height: 40\n",
    ));
    zbus::block_on(async {
        let baseline_revision = register_panel(&service.connection).await;
        let mut changes = signal_stream(&service.connection, "ConfigChanged").await;
        let mut reloaded = signal_stream(&service.connection, "ConfigReloaded").await;
        let mut reload_failed = signal_stream(&service.connection, "ConfigReloadFailed").await;

        fs::write(
            service.paths().system_schema_dir.join("config.panel.json"),
            encode_schema(&panel_schema_v2()).expect("v2 schema encodes"),
        )
        .expect("write system schema");
        fs::write(
            service.paths().user_config(),
            "schema_version: 1\nconfig:\n  panel:\n    height: 60\n",
        )
        .expect("write updated config.yaml");

        call_config::<(), _>(&service.connection, "Reload", &())
            .await
            .expect("combined reload succeeds");

        let message = reloaded
            .next()
            .await
            .expect("ConfigReloaded signal arrives")
            .expect("valid message");
        let (revision, namespaces, shadowed): (u64, Vec<String>, Vec<String>) =
            message.body().deserialize().expect("reload signal body");
        assert_eq!(
            revision,
            baseline_revision + 1,
            "user and schema changes share one revision"
        );
        assert_eq!(namespaces, vec!["config.panel".to_string()]);
        assert!(shadowed.is_empty());

        let signal = next_changed(&mut changes).await;
        assert_eq!(signal.2, baseline_revision);
        assert_eq!(signal.3, revision);
        assert_eq!(signal.4, "reload");
        assert_eq!(
            signal
                .5
                .get("config.panel.height")
                .and_then(|v| i64::try_from(v).ok()),
            Some(60)
        );
        assert_eq!(
            signal
                .5
                .get("config.panel.position")
                .and_then(|v| value_from_variant(v).ok()),
            Some(Value::String("top".to_string()))
        );
        let metadata = next_changed(&mut changes).await;
        assert_eq!(metadata.0, "meta");
        assert_eq!(metadata.2, metadata.3);
        assert!(metadata.5.contains_key("meta.namespaces"));
        assert!(
            changes.next().now_or_never().is_none(),
            "the combined reload emits one config event and one metadata event"
        );
        assert_eq!(
            namespace_status(&service.connection, "config.panel")
                .await
                .as_deref(),
            Some("active")
        );

        let mut v3 = panel_schema_v2();
        v3.schema_version = 3;
        v3.keys.insert(
            "future".to_string(),
            KeyDefinition {
                kind: ValueKind::Int,
                default: Value::Integer(7),
                writable: true,
                description: None,
                constraints: Constraints::default(),
                children: BTreeMap::new(),
            },
        );
        fs::write(
            service.paths().system_schema_dir.join("config.panel.json"),
            encode_schema(&v3).expect("v3 schema encodes"),
        )
        .expect("write upgraded system schema");
        fs::write(
            service.paths().user_config(),
            "schema_version: 1\nconfig:\n  panel:\n    height: [not-an-int]\n",
        )
        .expect("write invalid config.yaml");

        let error = call_config::<(), _>(&service.connection, "Reload", &())
            .await
            .expect_err("invalid reload fails");
        assert_eq!(error_name(&error), "org.theos.Session1.Error.RELOAD_FAILED");
        assert!(
            reload_failed.next().now_or_never().is_some(),
            "failed reload emits ConfigReloadFailed"
        );
        assert!(
            changes.next().now_or_never().is_none(),
            "failed reload emits no ConfigChanged"
        );

        let (_, current_revision, revisions, data) =
            snapshot_data(&service.connection, vec!["config.panel".to_string()]).await;
        assert_eq!(current_revision, revision);
        assert_eq!(revisions.get("config.panel"), Some(&revision));
        assert_eq!(
            data.get("config.panel.height")
                .and_then(|v| i64::try_from(v).ok()),
            Some(60)
        );
        assert!(!data.contains_key("config.panel.future"));
    });
}

#[test]
fn registry_enforces_program_ownership_and_presence() {
    let service = TestService::start(None);
    zbus::block_on(async {
        let owner = &service.connection;
        register_panel(owner).await;
        call_config::<(u64, bool), _>(
            owner,
            "Set",
            &("config.panel.height", i64_value(72), WireMap::new()),
        )
        .await
        .expect("value is set while active");

        let other = service.bus.connect().await;
        let schema = schema_to_wire(&panel_schema()).expect("schema wire");
        let error = call_registry::<u64, _>(
            &other,
            "Register",
            &("org.theos.panel", "config.panel", schema),
        )
        .await
        .expect_err("non-owner cannot register");
        assert_eq!(
            error_name(&error),
            "org.theos.Session1.Error.NAMESPACE_CONFLICT"
        );

        let denied = call_registry::<(), _>(&other, "Unregister", &("config.panel",))
            .await
            .expect_err("non-owner cannot unregister");
        assert_eq!(
            error_name(&denied),
            "org.theos.Session1.Error.NAMESPACE_CONFLICT"
        );
        assert_eq!(
            namespace_status(owner, "config.panel").await.as_deref(),
            Some("active"),
            "denied Unregister leaves the namespace active"
        );

        let fdo = fdo::DBusProxy::new(owner).await.expect("DBus proxy");
        fdo.release_name(program_name())
            .await
            .expect("program releases its name");
        let mut inactive = false;
        for _ in 0..100 {
            let (_, _, _, data) = snapshot_data(owner, vec!["meta".to_string()]).await;
            let variant = data
                .get("meta.namespaces")
                .expect("namespace metadata exists");
            let value = value_from_variant(variant).expect("metadata value");
            let Value::Object(namespaces) = value else {
                panic!("meta.namespaces is an object");
            };
            let Value::Object(entry) = namespaces
                .get("config.panel")
                .expect("registered namespace is present")
            else {
                panic!("namespace entry is an object");
            };
            if entry.get("status") == Some(&Value::String("inactive".to_string())) {
                inactive = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(inactive, "program disappearance marks namespace inactive");

        let (revision, _, _, data) = snapshot_data(owner, vec!["config.panel".to_string()]).await;
        assert_eq!(
            data.get("config.panel.height")
                .and_then(|v| i64::try_from(v).ok()),
            Some(72),
            "values survive program disappearance"
        );

        fdo.request_name(program_name(), fdo::RequestNameFlags::default())
            .await
            .expect("program reacquires its name");
        let schema = schema_to_wire(&panel_schema()).expect("schema wire");
        call_registry::<u64, _>(
            owner,
            "Register",
            &("org.theos.panel", "config.panel", schema),
        )
        .await
        .expect("re-registration succeeds");
        let (after, _, _, _) = snapshot_data(owner, vec!["config.panel".to_string()]).await;
        assert_eq!(
            after, revision,
            "re-registration creates no config revision"
        );

        call_registry::<(), _>(owner, "Unregister", &("config.panel",))
            .await
            .expect("Unregister succeeds");
        let (_, _, _, data) = snapshot_data(owner, vec!["config.panel".to_string()]).await;
        assert_eq!(
            data.get("config.panel.height")
                .and_then(|v| i64::try_from(v).ok()),
            Some(72),
            "Unregister does not delete values"
        );
    });
}

#[test]
fn error_mapping_uses_stable_protocol_codes() {
    let service = TestService::start(None);
    zbus::block_on(async {
        register_strict(&service.connection).await;

        let cases = [
            (
                "UNKNOWN_KEY",
                call_config::<(u64, bool), _>(
                    &service.connection,
                    "Set",
                    &("config.strict.missing", i64_value(1), WireMap::new()),
                )
                .await
                .expect_err("unknown key fails"),
            ),
            (
                "READ_ONLY_KEY",
                call_config::<(u64, bool), _>(
                    &service.connection,
                    "Set",
                    &("meta.instance_id", i64_value(1), WireMap::new()),
                )
                .await
                .expect_err("meta is read-only"),
            ),
            (
                "INVALID_VALUE",
                call_config::<(u64, bool), _>(
                    &service.connection,
                    "Set",
                    &("config.strict.height", i64_value(9999), WireMap::new()),
                )
                .await
                .expect_err("out-of-range value fails"),
            ),
            (
                "REVISION_CONFLICT",
                call_config::<(u64, bool), _>(
                    &service.connection,
                    "Set",
                    &(
                        "config.strict.height",
                        i64_value(53),
                        options([("expected_revision", u64_option(999))]),
                    ),
                )
                .await
                .expect_err("expected revision mismatches"),
            ),
            (
                "INVALID_VALUE",
                call_config::<(u64, bool), _>(
                    &service.connection,
                    "Set",
                    &(
                        "config.strict.height",
                        i64_value(53),
                        options([("typo", bool_option(true))]),
                    ),
                )
                .await
                .expect_err("unknown option fails"),
            ),
            (
                "RATE_LIMITED",
                call_config::<(u64, bool), _>(
                    &service.connection,
                    "Set",
                    &(
                        "config.strict.height",
                        OwnedVariant::try_from(Variant::new("x".repeat(70 * 1024).as_str()))
                            .expect("large variant"),
                        WireMap::new(),
                    ),
                )
                .await
                .expect_err("oversized payload fails"),
            ),
        ];
        for (expected, error) in cases {
            assert_eq!(
                error_name(&error),
                format!("org.theos.Session1.Error.{expected}")
            );
        }

        let bad_schema = WireMap::from([(
            "namespace".to_string(),
            OwnedVariant::try_from(Variant::new("config.broken")).expect("string variant"),
        )]);
        let error = call_registry::<u64, _>(
            &service.connection,
            "Register",
            &("org.theos.panel", "config.broken", bad_schema),
        )
        .await
        .expect_err("malformed schema fails");
        assert_eq!(
            error_name(&error),
            "org.theos.Session1.Error.SCHEMA_VALIDATION_FAILED"
        );

        for (code, name) in [
            (ErrorCode::UnsupportedProtocol, "UNSUPPORTED_PROTOCOL"),
            (ErrorCode::PersistenceFailed, "PERSISTENCE_FAILED"),
            (ErrorCode::InvalidConfig, "INVALID_CONFIG"),
        ] {
            let mapped: SessionError = ConfigError::new(code, "diagnostic").into();
            assert_eq!(mapped.code(), name);
        }
    });
}

#[test]
fn durability_methods_report_applied_and_durable_state() {
    let service = TestService::start(None);
    zbus::block_on(async {
        register_panel(&service.connection).await;
        let mut persisted = signal_stream(&service.connection, "Persisted").await;

        let applied = call_config::<(u64, bool), _>(
            &service.connection,
            "Set",
            &(
                "config.panel.height",
                i64_value(64),
                options([("wait_durable", bool_option(false))]),
            ),
        )
        .await
        .expect("Set succeeds");
        assert!(!applied.1, "mutation is applied but not yet durable");

        let durable_revision: u64 = call_config(&service.connection, "Flush", &())
            .await
            .expect("Flush succeeds");
        assert_eq!(durable_revision, applied.0);
        let message = persisted
            .next()
            .await
            .expect("Persisted signal arrives")
            .expect("valid message");
        let (instance_id, revision): (String, u64) =
            message.body().deserialize().expect("Persisted body");
        assert!(!instance_id.is_empty());
        assert_eq!(revision, applied.0);

        let (_, _, _, meta) = snapshot_data(&service.connection, vec!["meta".to_string()]).await;
        let value = value_from_variant(meta.get("meta.persistence").expect("persistence metadata"))
            .expect("persistence value");
        let Value::Object(fields) = value else {
            panic!("meta.persistence is an object");
        };
        assert_eq!(
            fields.get("durable_revision"),
            Some(&Value::Integer(durable_revision as i64))
        );

        let waited = call_config::<(u64, bool), _>(
            &service.connection,
            "Set",
            &(
                "config.panel.height",
                i64_value(65),
                options([("wait_durable", bool_option(true))]),
            ),
        )
        .await
        .expect("wait_durable Set succeeds");
        assert!(waited.1, "wait_durable reports durability");
    });
}

#[test]
fn mutation_is_broadcast_when_durability_wait_fails() {
    let service =
        TestService::start_with_files(None, Some(r#"{"schema_version":2,"overrides":{}}"#));
    zbus::block_on(async {
        register_panel(&service.connection).await;
        let mut changes = signal_stream(&service.connection, "ConfigChanged").await;

        let error = call_config::<(u64, bool), _>(
            &service.connection,
            "Set",
            &(
                "config.panel.height",
                i64_value(64),
                options([("wait_durable", bool_option(true))]),
            ),
        )
        .await
        .expect_err("durability wait fails");
        assert_eq!(
            error_name(&error),
            "org.theos.Session1.Error.UNSUPPORTED_PROTOCOL"
        );

        let signal = next_changed(&mut changes).await;
        assert_eq!(signal.0, "config.panel");
        assert_eq!(signal.4, "set");
        assert_eq!(
            signal
                .5
                .get("config.panel.height")
                .and_then(|v| i64::try_from(v).ok()),
            Some(64)
        );
    });
}

#[test]
fn dormant_namespaces_are_reported_and_become_active_on_registration() {
    let namespace_name = "extensions.org_theos_note";
    let path_name = "extensions.org_theos_note.label";
    let overrides = encode_overrides(&ConfigMap::from_entries([(
        ConfigPath::parse(path_name).expect("valid path"),
        Value::String("kept".to_string()),
    )]))
    .expect("overrides encode");
    let overrides = String::from_utf8(overrides).expect("overrides are UTF-8");
    let service = TestService::start_with_program_files(&overrides, &["org.theos.note"]);

    zbus::block_on(async {
        assert_eq!(
            namespace_status(&service.connection, namespace_name)
                .await
                .as_deref(),
            Some("dormant")
        );
        let (_, _, _, data) =
            snapshot_data(&service.connection, vec![namespace_name.to_string()]).await;
        assert!(!data.contains_key(path_name));

        let error = call_config::<(u64, bool), _>(
            &service.connection,
            "Set",
            &(path_name, i64_value(1), WireMap::new()),
        )
        .await
        .expect_err("dormant values are not writable");
        assert_eq!(error_name(&error), "org.theos.Session1.Error.UNKNOWN_KEY");

        let mut schema = panel_schema();
        schema.namespace = Namespace::parse(namespace_name).expect("valid namespace");
        schema.owner = ProgramId::parse("org.theos.note").expect("valid owner");
        schema.custom = false;
        schema.keys = BTreeMap::from([(
            "label".to_string(),
            KeyDefinition::new(ValueKind::String, Value::String(String::new())),
        )]);
        let wire = schema_to_wire(&schema).expect("schema wire");
        let program = &service.program_connections[0];
        call_registry::<u64, _>(
            program,
            "Register",
            &("org.theos.note", namespace_name, wire),
        )
        .await
        .expect("owner registers missing schema");

        assert_eq!(
            namespace_status(&service.connection, namespace_name)
                .await
                .as_deref(),
            Some("active")
        );
        let (_, _, _, data) =
            snapshot_data(&service.connection, vec![namespace_name.to_string()]).await;
        assert_eq!(
            data.get(path_name)
                .and_then(|value| value_from_variant(value).ok()),
            Some(Value::String("kept".to_string()))
        );
    });
}

#[test]
fn startup_presence_is_reconciled_and_metadata_changes_are_announced() {
    let service = TestService::start_with_lifecycle(&[panel_schema()], &["org.theos.panel"]);

    zbus::block_on(async {
        assert_eq!(
            namespace_status(&service.connection, "config.panel")
                .await
                .as_deref(),
            Some("active"),
            "a program already on the bus is active at startup"
        );

        let mut changes = signal_stream(&service.connection, "ConfigChanged").await;
        let program = &service.program_connections[0];
        let proxy = fdo::DBusProxy::new(program).await.expect("DBus proxy");
        proxy
            .release_name(program_name())
            .await
            .expect("program releases its name");

        let mut saw_metadata = false;
        for _ in 0..3 {
            let signal = next_changed(&mut changes).await;
            if signal.0 == "meta" {
                assert_eq!(signal.2, signal.3, "metadata changes do not revise config");
                assert!(signal.5.contains_key("meta.namespaces"));
                saw_metadata = true;
                break;
            }
        }
        assert!(saw_metadata, "meta.namespaces change is announced");

        let mut inactive = false;
        for _ in 0..100 {
            if namespace_status(&service.connection, "config.panel")
                .await
                .as_deref()
                == Some("inactive")
            {
                inactive = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(inactive, "program disappearance marks namespace inactive");
    });
}
