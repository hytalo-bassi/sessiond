//! End-to-end tests for `theosctl` against a private D-Bus service.
//!
//! Each test launches the real binary with `DBUS_SESSION_BUS_ADDRESS` pointing
//! at a private bus. This verifies parsing, service calls, output and exit
//! codes without depending on a desktop session or mutating process-wide
//! environment variables.

use std::collections::BTreeMap;
use std::fs;
use std::io::{BufRead, BufReader};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, channel};
use std::time::Duration;

use serde_json::Value as JsonValue;
use theos_sessiond::dbus::{OBJECT_PATH, SERVICE_NAME, WireMap, schema_to_wire};
use theos_sessiond::error::ErrorCode;
use theos_sessiond::persistence::StorePaths;
use theos_sessiond::registry::ProgramId;
use theos_sessiond::schema::{Constraints, KeyDefinition, Schema, ValueKind};
use theos_sessiond::{Namespace, SessionClient, SessionDaemon, Value};
use zbus::Connection;
use zbus::connection::Builder as ConnectionBuilder;
use zbus::fdo;
use zbus::names::{BusName, WellKnownName};

const WAIT_TIMEOUT: Duration = Duration::from_secs(5);
const NO_EVENT_TIMEOUT: Duration = Duration::from_millis(300);
const PANEL_CONFIG: &str = "schema_version: 1\nconfig:\n  panel:\n    height: 40\n";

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
}

impl TestService {
    fn start() -> Self {
        let bus = PrivateBus::start();
        let root = std::env::temp_dir().join(format!(
            "theos-cli-{}-{}",
            std::process::id(),
            NEXT_ID.fetch_add(1, Ordering::Relaxed)
        ));
        let config_dir = root.join("config");
        let state_dir = root.join("state");
        let system_dir = root.join("system-schemas");
        fs::create_dir_all(&config_dir).expect("create config dir");
        fs::create_dir_all(&state_dir).expect("create state dir");
        fs::create_dir_all(&system_dir).expect("create system schema dir");
        fs::write(config_dir.join("config.yaml"), PANEL_CONFIG).expect("write config.yaml");
        let paths = StorePaths::new(config_dir, state_dir).with_system_schema_dir(&system_dir);

        let daemon_connection =
            zbus::block_on(ConnectionBuilder::address(bus.address.as_str()).build())
                .expect("daemon connects to private bus");
        let daemon = Arc::new(
            SessionDaemon::start(daemon_connection, paths).expect("daemon starts on private bus"),
        );
        let runner = Arc::clone(&daemon);
        std::thread::spawn(move || runner.run());

        let connection = zbus::block_on(ConnectionBuilder::address(bus.address.as_str()).build())
            .expect("client connects to private bus");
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
        }
    }

    fn client(&self) -> SessionClient {
        SessionClient::from_connection(self.connection.clone())
    }

    fn run(&self, args: &[&str]) -> std::process::Output {
        Command::new(env!("CARGO_BIN_EXE_theosctl"))
            .env("DBUS_SESSION_BUS_ADDRESS", &self.bus.address)
            .args(args)
            .output()
            .expect("theosctl runs")
    }
}

impl Drop for TestService {
    fn drop(&mut self) {
        self.daemon.shutdown();
        let _ = fs::remove_dir_all(&self.root);
    }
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

fn register_panel(service: &TestService) {
    zbus::block_on(async {
        let proxy = fdo::DBusProxy::new(&service.connection)
            .await
            .expect("DBus proxy for registration");
        proxy
            .request_name(
                WellKnownName::try_from("org.theos.panel").expect("valid program name"),
                fdo::RequestNameFlags::default(),
            )
            .await
            .expect("program owns its well-known name");
        let schema = schema_to_wire(&panel_schema()).expect("schema converts to a{sv}");
        service
            .connection
            .call_method(
                Some(SERVICE_NAME),
                OBJECT_PATH,
                Some("org.theos.Session1.Registry"),
                "Register",
                &("org.theos.panel", "config.panel", schema),
            )
            .await
            .expect("Register succeeds");
    });
}

fn stdout_json(output: &std::process::Output) -> JsonValue {
    assert!(
        output.status.success(),
        "command failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).expect("stdout is valid JSON")
}

fn stderr_json(output: &std::process::Output) -> JsonValue {
    serde_json::from_slice(&output.stderr).expect("stderr is valid JSON")
}

struct CliProcess {
    child: Child,
    events: Receiver<String>,
}

impl CliProcess {
    fn spawn(service: &TestService, args: &[&str]) -> (Self, std::sync::mpsc::Receiver<String>) {
        let mut child = Command::new(env!("CARGO_BIN_EXE_theosctl"))
            .env("DBUS_SESSION_BUS_ADDRESS", &service.bus.address)
            .args(args)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("watch process starts");

        let (ready_tx, ready_rx) = channel();
        let stderr = child.stderr.take().expect("watch stderr is piped");
        std::thread::spawn(move || {
            let mut reader = BufReader::new(stderr);
            let mut line = String::new();
            if reader.read_line(&mut line).is_ok() {
                let _ = ready_tx.send(line);
            }
        });

        let (event_tx, event_rx) = channel();
        let stdout = child.stdout.take().expect("watch stdout is piped");
        std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines() {
                match line {
                    Ok(line) => {
                        if event_tx.send(line).is_err() {
                            break;
                        }
                    }
                    Err(_) => break,
                }
            }
        });

        (
            Self {
                child,
                events: event_rx,
            },
            ready_rx,
        )
    }

    fn wait_ready(ready: &Receiver<String>) {
        let line = ready
            .recv_timeout(WAIT_TIMEOUT)
            .expect("watch becomes ready");
        assert!(
            line.contains("watching config.panel"),
            "unexpected readiness line: {line}"
        );
    }

    fn next_event(&self) -> JsonValue {
        let line = self
            .events
            .recv_timeout(WAIT_TIMEOUT)
            .expect("event arrives");
        serde_json::from_str(&line).expect("event line is valid JSON")
    }
}

impl Drop for CliProcess {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[test]
fn service_commands_follow_the_public_api() {
    let service = TestService::start();
    register_panel(&service);

    let initial = stdout_json(&service.run(&["get", "config.panel.height", "--json"]));
    assert_eq!(initial["command"], "get");
    assert_eq!(initial["path"], "config.panel.height");
    assert_eq!(initial["value"], 40);
    let initial_revision = initial["revision"].as_u64().expect("numeric revision");

    let applied = stdout_json(&service.run(&[
        "set",
        "config.panel.height",
        "48",
        "--wait-durable",
        "--json",
    ]));
    assert_eq!(applied["command"], "set");
    assert_eq!(applied["value"], JsonValue::Null);
    assert_eq!(applied["durable"], true);
    let applied_revision = applied["revision"].as_u64().expect("numeric revision");
    assert!(applied_revision > initial_revision);

    let text = service.run(&["get", "config.panel.height"]);
    assert!(text.status.success());
    assert_eq!(String::from_utf8_lossy(&text.stdout).trim(), "48");

    let schema = stdout_json(&service.run(&["schema", "show", "config.panel", "--json"]));
    assert_eq!(schema["command"], "schema_show");
    assert_eq!(schema["namespace"], "config.panel");
    assert!(schema["schema"]["keys"].is_object());

    let flushed = stdout_json(&service.run(&["config", "flush", "--json"]));
    assert!(
        flushed["durable_revision"]
            .as_u64()
            .expect("durable revision")
            >= applied_revision
    );

    let reloaded = stdout_json(&service.run(&["config", "reload", "--json"]));
    assert_eq!(reloaded["command"], "config_reload");

    let status = stdout_json(&service.run(&["status", "--json"]));
    assert_eq!(status["command"], "status");
    assert!(status["instance_id"].as_str().expect("instance id").len() > 8);
    assert!(status["revision"].as_u64().expect("revision") > 0);
    assert!(status["protocol_version"].is_string());
    assert!(status["persistence"].is_object());

    let reset = stdout_json(&service.run(&["reset", "config.panel.height", "--json"]));
    assert_eq!(reset["command"], "reset");
    assert!(reset["revision"].as_u64().expect("revision") > applied_revision);

    // The CLI and a direct client observe the same authoritative revision.
    let snapshot = zbus::block_on(service.client().snapshot(&[])).expect("snapshot succeeds");
    assert_eq!(
        snapshot.revision,
        reset["revision"].as_u64().expect("revision")
    );
}

#[test]
fn json_mode_and_exit_codes_are_stable() {
    let service = TestService::start();
    register_panel(&service);

    let usage = service.run(&["--json"]);
    assert_eq!(usage.status.code(), Some(2));
    assert!(usage.stdout.is_empty());
    assert_eq!(stderr_json(&usage)["error"]["code"], "USAGE");

    let unknown = service.run(&["get", "config.panel.unknown", "--json"]);
    assert_eq!(unknown.status.code(), Some(1));
    assert!(unknown.stdout.is_empty());
    assert_eq!(
        stderr_json(&unknown)["error"]["code"],
        ErrorCode::UnknownKey.as_str()
    );

    let text_error = service.run(&["get", "config.panel.unknown"]);
    assert_eq!(text_error.status.code(), Some(1));
    let message = String::from_utf8_lossy(&text_error.stderr);
    assert!(
        message.contains(ErrorCode::UnknownKey.as_str()),
        "{message}"
    );

    let success = service.run(&["get", "config.panel.height", "--json"]);
    assert_eq!(success.status.code(), Some(0));
    assert!(success.stderr.is_empty());
    assert!(stdout_json(&success)["value"].is_number());

    let conflict = service.run(&[
        "set",
        "config.panel.height",
        "52",
        "--expected-revision",
        "999999",
        "--json",
    ]);
    assert_eq!(conflict.status.code(), Some(1));
    assert_eq!(
        stderr_json(&conflict)["error"]["code"],
        ErrorCode::RevisionConflict.as_str()
    );

    let invalid_revision =
        service.run(&["set", "config.panel.height", "52", "--expected-revision=x"]);
    assert_eq!(invalid_revision.status.code(), Some(2));
    let message = String::from_utf8_lossy(&invalid_revision.stderr);
    assert!(message.contains("unsigned integer"), "{message}");
}

#[test]
fn watch_reports_live_changes_as_json() {
    let service = TestService::start();
    register_panel(&service);

    let (watcher, ready) = CliProcess::spawn(&service, &["watch", "config.panel", "--json"]);
    CliProcess::wait_ready(&ready);

    // Set a new value and then repeat it: no-op mutations must not emit events.
    let options = WireMap::new();
    zbus::block_on(
        service
            .client()
            .set("config.panel.height", &Value::Integer(56), &options),
    )
    .expect("remote mutation succeeds");
    zbus::block_on(
        service
            .client()
            .set("config.panel.height", &Value::Integer(56), &options),
    )
    .expect("no-op mutation succeeds");

    let event = watcher.next_event();
    assert_eq!(event["event"], "ConfigChanged");
    assert_eq!(event["namespace"], "config.panel");
    assert_eq!(event["changes"]["config.panel.height"], 56);
    assert!(event["instance_id"].as_str().expect("instance id").len() > 8);

    assert!(
        watcher.events.recv_timeout(NO_EVENT_TIMEOUT).is_err(),
        "no-op mutation emitted an extra event"
    );
}
