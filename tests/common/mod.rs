//! Private-bus harness shared by synchronization and cross-phase tests.
#![allow(dead_code)]

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use theos_sessiond::dbus::{REGISTRY_INTERFACE, SERVICE_NAME, WireMap, schema_to_wire};
use theos_sessiond::persistence::StorePaths;
use theos_sessiond::registry::{ProgramId, SchemaOrigin};
use theos_sessiond::schema::{Constraints, KeyDefinition, Schema, ValueKind};
use theos_sessiond::value::Value;
use theos_sessiond::{Engine, Namespace, SessionClient, SessionDaemon};
use zbus::OwnedVariant;
use zbus::connection::Builder as ConnectionBuilder;
use zbus::fdo;
use zbus::names::{BusName, WellKnownName};

static NEXT_ID: AtomicU64 = AtomicU64::new(0);

/// A private session bus started for one test.
pub struct PrivateBus {
    pub address: String,
    pid: u32,
}

impl PrivateBus {
    pub fn start() -> Self {
        let output = Command::new("dbus-daemon")
            .args(["--session", "--fork", "--print-address=1", "--print-pid=1"])
            .output()
            .expect("dbus-daemon must be installed for D-Bus integration tests");
        assert!(
            output.status.success(),
            "dbus-daemon failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let stdout = String::from_utf8(output.stdout).expect("bus address is UTF-8");
        let mut lines = stdout.lines();
        let address = lines.next().expect("bus prints an address").to_string();
        let pid = lines
            .next()
            .expect("bus prints a pid")
            .trim()
            .parse::<u32>()
            .expect("valid pid");
        Self { address, pid }
    }

    pub fn connect(&self) -> zbus::Connection {
        zbus::block_on(ConnectionBuilder::address(self.address.as_str()).build())
            .expect("client connects to private bus")
    }
}

impl Drop for PrivateBus {
    fn drop(&mut self) {
        let _ = Command::new("kill").arg(self.pid.to_string()).status();
    }
}

/// A daemon and its files on a private bus.
pub struct TestService {
    pub bus: PrivateBus,
    pub connection: zbus::Connection,
    daemon: Option<Arc<SessionDaemon>>,
    pub root: PathBuf,
}

impl TestService {
    pub fn start() -> Self {
        let bus = PrivateBus::start();
        let root = std::env::temp_dir().join(format!(
            "theos-sync-{}-{}",
            std::process::id(),
            NEXT_ID.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(root.join("config")).expect("create config dir");
        fs::create_dir_all(root.join("state")).expect("create state dir");
        fs::create_dir_all(root.join("system-schemas")).expect("create schema dir");
        let daemon = start_daemon(&bus, &root);
        let connection = bus.connect();
        Self {
            bus,
            connection,
            daemon: Some(daemon),
            root,
        }
    }

    pub fn daemon(&self) -> &Arc<SessionDaemon> {
        self.daemon.as_ref().expect("daemon is running")
    }

    pub fn paths(&self) -> StorePaths {
        StorePaths::new(self.root.join("config"), self.root.join("state"))
            .with_system_schema_dir(self.root.join("system-schemas"))
    }

    pub fn client(&self) -> SessionClient {
        SessionClient::from_connection(self.connection.clone())
    }

    /// Stops the current daemon and starts a fresh lifetime on the same files.
    ///
    /// This is async because `SessionDaemon::start` uses `zbus::block_on`
    /// internally; starting it from an async test must happen on another thread.
    pub async fn restart(&mut self) {
        let old = self.daemon.take().expect("daemon is running");
        let (stopped_sender, stopped_receiver) = std::sync::mpsc::sync_channel(1);
        std::thread::spawn(move || {
            old.shutdown();
            drop(old);
            let _ = stopped_sender.send(());
        });
        wait_for_owner_async(&self.connection, false).await;
        while stopped_receiver.try_recv().is_err() {
            std::thread::sleep(Duration::from_millis(10));
        }

        let address = self.bus.address.clone();
        let root = self.root.clone();
        let (sender, receiver) = std::sync::mpsc::sync_channel(1);
        std::thread::spawn(move || {
            let connection = zbus::block_on(ConnectionBuilder::address(address.as_str()).build())
                .expect("daemon connects to private bus");
            let paths = StorePaths::new(root.join("config"), root.join("state"))
                .with_system_schema_dir(root.join("system-schemas"));
            let daemon = Arc::new(SessionDaemon::start(connection, paths).expect("daemon starts"));
            let runner = Arc::clone(&daemon);
            sender.send(daemon).expect("receiver waits for daemon");
            runner.run();
        });
        let daemon = loop {
            match receiver.try_recv() {
                Ok(daemon) => break daemon,
                Err(std::sync::mpsc::TryRecvError::Empty) => {
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(error) => panic!("daemon thread failed: {error}"),
            }
        };
        wait_for_owner_async(&self.connection, true).await;
        self.daemon = Some(daemon);
    }
}

impl Drop for TestService {
    fn drop(&mut self) {
        if let Some(daemon) = self.daemon.take() {
            daemon.shutdown();
        }
        let _ = fs::remove_dir_all(&self.root);
    }
}

pub async fn wait_for_owner_async(connection: &zbus::Connection, expected: bool) {
    let name = BusName::try_from(SERVICE_NAME).expect("valid service name");
    let proxy = fdo::DBusProxy::new(connection).await.expect("DBus proxy");
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        if proxy.name_has_owner(name.clone()).await.unwrap_or(false) == expected {
            return;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    panic!("service owner did not become {expected}");
}

fn start_daemon(bus: &PrivateBus, root: &Path) -> Arc<SessionDaemon> {
    let daemon_connection = bus.connect();
    let daemon = Arc::new(
        SessionDaemon::start(
            daemon_connection,
            StorePaths::new(root.join("config"), root.join("state"))
                .with_system_schema_dir(root.join("system-schemas")),
        )
        .expect("daemon starts"),
    );
    let runner = Arc::clone(&daemon);
    std::thread::spawn(move || runner.run());
    wait_for_owner(&bus.connect(), true);
    daemon
}

pub fn wait_for_owner(connection: &zbus::Connection, expected: bool) {
    let name = BusName::try_from(SERVICE_NAME).expect("valid service name");
    let proxy = zbus::block_on(fdo::DBusProxy::new(connection)).expect("DBus proxy");
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        if zbus::block_on(proxy.name_has_owner(name.clone())).unwrap_or(false) == expected {
            return;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    panic!("service owner did not become {expected}");
}

async fn call<T, B>(connection: &zbus::Connection, interface: &str, method: &str, body: &B) -> T
where
    T: serde::de::DeserializeOwned + zbus::DynamicType + zbus::wire::Type,
    B: serde::Serialize + zbus::DynamicType,
{
    let reply = connection
        .call_method(
            Some(SERVICE_NAME),
            theos_sessiond::OBJECT_PATH,
            Some(interface),
            method,
            body,
        )
        .await
        .unwrap_or_else(|error| panic!("{method} failed: {error}"));
    reply.body().deserialize::<T>().expect("reply decodes")
}

/// The schema used by the end-to-end tests.
pub fn panel_schema() -> Schema {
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

/// Registers the standard panel schema directly in an engine.
pub fn register_panel_in_engine(engine: &mut Engine) {
    engine
        .register_schema(
            &ProgramId::parse("org.theos.panel").expect("valid program"),
            panel_schema(),
            SchemaOrigin::Registered,
            true,
        )
        .expect("schema registers");
}

/// Registers the standard panel schema and name on the private bus.
pub async fn register_panel(connection: &zbus::Connection) -> u64 {
    let proxy = fdo::DBusProxy::new(connection)
        .await
        .expect("DBus proxy for registration");
    proxy
        .request_name(
            WellKnownName::try_from("org.theos.panel").expect("valid program name"),
            fdo::RequestNameFlags::default(),
        )
        .await
        .expect("program owns its name");
    let wire = schema_to_wire(&panel_schema()).expect("schema converts");
    call::<u64, _>(
        connection,
        REGISTRY_INTERFACE,
        "Register",
        &("org.theos.panel", "config.panel", wire),
    )
    .await
}

pub fn durable_options() -> WireMap {
    WireMap::from([(
        "wait_durable".to_string(),
        OwnedVariant::try_from(zbus::Variant::Bool(true)).expect("bool variant"),
    )])
}

/// Sets the panel height with durability requested.
pub async fn set_panel_height(service: &TestService, height: i64) -> u64 {
    let (revision, _) = call::<(u64, bool), _>(
        &service.connection,
        theos_sessiond::CONFIG_INTERFACE,
        "Set",
        &(
            "config.panel.height".to_string(),
            theos_sessiond::dbus::owned_variant_from_value(&Value::Integer(height))
                .expect("value variant"),
            durable_options(),
        ),
    )
    .await;
    revision
}

/// Reads one value through the public client API.
pub async fn read_value(client: &SessionClient, path: &str) -> Value {
    client.get(path).await.expect("value is readable").value
}
