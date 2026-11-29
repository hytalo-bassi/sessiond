//! Real-process tests for the standalone `theos-sessiond` executable.
//!
//! Each test starts a private session bus and launches the actual binary as a
//! separate process. This verifies service lifecycle behavior that an
//! in-process daemon test cannot: independent startup, bus-name ownership,
//! termination signals, and process exit status.

mod common;

use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use common::{PrivateBus, panel_schema};
use theos_sessiond::daemon::{EXIT_NAME_TAKEN, EXIT_STARTUP};
use theos_sessiond::dbus::SERVICE_NAME;
use theos_sessiond::serialization::encode_schema;
use theos_sessiond::{SessionClient, Value};
use zbus::Connection;
use zbus::fdo;
use zbus::names::BusName;

const WAIT_TIMEOUT: Duration = Duration::from_secs(5);
const PANEL_CONFIG: &str = "schema_version: 1\nconfig:\n  panel:\n    height: 40\n";
const DAEMON_BINARY: &str = env!("CARGO_BIN_EXE_theos-sessiond");

static NEXT_ID: AtomicU64 = AtomicU64::new(0);

struct TestEnv {
    bus: PrivateBus,
    root: PathBuf,
    config_home: PathBuf,
    state_home: PathBuf,
    state_dir: PathBuf,
    schema_dir: PathBuf,
    next_process: AtomicU64,
}

impl TestEnv {
    fn new(prefix: &str) -> Self {
        let bus = PrivateBus::start();
        let root = std::env::temp_dir().join(format!(
            "theos-daemon-{}-{}-{}",
            prefix,
            std::process::id(),
            NEXT_ID.fetch_add(1, Ordering::Relaxed)
        ));
        let config_home = root.join("config-home");
        let state_home = root.join("state-home");
        let config_dir = config_home.join("theos");
        let state_dir = state_home.join("theos");
        let schema_dir = root.join("schemas");
        fs::create_dir_all(&config_dir).expect("create config dir");
        fs::create_dir_all(&state_dir).expect("create state dir");
        fs::create_dir_all(&schema_dir).expect("create system schema dir");
        fs::write(config_dir.join("config.yaml"), PANEL_CONFIG).expect("write config.yaml");

        fs::write(
            schema_dir.join("config.panel.json"),
            encode_schema(&panel_schema()).expect("schema encodes"),
        )
        .expect("write system schema");

        Self {
            bus,
            root,
            config_home,
            state_home,
            state_dir,
            schema_dir,
            next_process: AtomicU64::new(0),
        }
    }

    fn connection(&self) -> Connection {
        self.bus.connect()
    }

    fn client(&self) -> SessionClient {
        SessionClient::from_connection(self.connection())
    }

    fn spawn(&self, args: &[&str]) -> DaemonProcess {
        self.spawn_with_state(args, None)
    }

    fn spawn_with_state(&self, args: &[&str], state_home: Option<&Path>) -> DaemonProcess {
        let index = self.next_process.fetch_add(1, Ordering::Relaxed);
        let stderr_path = self.root.join(format!("daemon-{index}.stderr"));
        let stderr = File::create(&stderr_path).expect("create daemon stderr file");
        let state_home = state_home.unwrap_or(&self.state_home);
        let child = Command::new(DAEMON_BINARY)
            .args(args)
            .env("DBUS_SESSION_BUS_ADDRESS", &self.bus.address)
            .env("HOME", &self.root)
            .env("XDG_CONFIG_HOME", &self.config_home)
            .env("XDG_STATE_HOME", state_home)
            .arg("--system-schema-dir")
            .arg(&self.schema_dir)
            .stderr(Stdio::from(stderr))
            .stdout(Stdio::null())
            .spawn()
            .expect("spawn daemon binary");
        DaemonProcess { child, stderr_path }
    }
}

impl Drop for TestEnv {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

struct DaemonProcess {
    child: Child,
    stderr_path: PathBuf,
}

impl DaemonProcess {
    fn signal(&self, name: &str) {
        let status = Command::new("kill")
            .args(["-s", name, &self.child.id().to_string()])
            .status()
            .expect("send termination signal");
        assert!(status.success(), "kill -{name} failed");
    }

    fn wait(&mut self, timeout: Duration) -> ExitStatus {
        let deadline = Instant::now() + timeout;
        loop {
            if let Some(status) = self.child.try_wait().expect("check daemon process") {
                return status;
            }
            if Instant::now() >= deadline {
                let _ = self.child.kill();
                let _ = self.child.wait();
                panic!("daemon did not exit within {timeout:?}: {}", self.stderr());
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    fn stderr(&self) -> String {
        fs::read_to_string(&self.stderr_path).unwrap_or_default()
    }
}

impl Drop for DaemonProcess {
    fn drop(&mut self) {
        if self.child.try_wait().ok().flatten().is_none() {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

fn wait_for_owner(connection: &Connection, expected: bool) {
    let name = BusName::try_from(SERVICE_NAME).expect("valid service name");
    let proxy = zbus::block_on(fdo::DBusProxy::new(connection)).expect("DBus proxy");
    let deadline = Instant::now() + WAIT_TIMEOUT;
    while Instant::now() < deadline {
        if zbus::block_on(proxy.name_has_owner(name.clone())).unwrap_or(false) == expected {
            return;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    panic!("service owner did not become {expected}");
}

#[test]
fn help_and_version_do_not_require_a_bus() {
    let env = TestEnv::new("help");
    for args in [["--help"], ["-V"]] {
        let output = Command::new(DAEMON_BINARY)
            .args(args)
            // A malformed address would fail if help or version tried to
            // connect to D-Bus.
            .env(
                "DBUS_SESSION_BUS_ADDRESS",
                "unix:path=/nonexistent-theos-bus",
            )
            .env("HOME", &env.root)
            .env("XDG_CONFIG_HOME", &env.config_home)
            .env("XDG_STATE_HOME", &env.state_home)
            .output()
            .expect("run daemon help or version");
        assert!(
            output.status.success(),
            "{} failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&output.stderr)
        );
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            stdout.contains("theos-sessiond"),
            "unexpected output: {stdout}"
        );
    }
}

#[test]
fn daemon_starts_independently_and_serves_direct_clients() {
    let env = TestEnv::new("independent");
    let mut daemon = env.spawn(&[]);
    wait_for_owner(&env.connection(), true);

    let client = env.client();
    let initial = zbus::block_on(client.get("config.panel.height")).expect("read height");
    assert_eq!(initial.value, Value::Integer(40));

    let options = theos_sessiond::mutation_options(None, true).expect("build options");
    let applied = zbus::block_on(client.set("config.panel.height", &Value::Integer(52), &options))
        .expect("write height");
    assert!(applied.durable);

    let updated = zbus::block_on(client.get("config.panel.height")).expect("read updated height");
    assert_eq!(updated.value, Value::Integer(52));
    assert!(updated.revision > initial.revision);

    daemon.signal("TERM");
    assert!(daemon.wait(WAIT_TIMEOUT).success());
}

#[test]
fn duplicate_daemon_is_rejected_when_name_is_taken() {
    let env = TestEnv::new("duplicate");
    let mut first = env.spawn(&[]);
    wait_for_owner(&env.connection(), true);

    let mut second = env.spawn(&[]);
    let status = second.wait(WAIT_TIMEOUT);
    assert_eq!(status.code(), Some(i32::from(EXIT_NAME_TAKEN)));
    assert!(
        second.stderr().contains("already owned"),
        "unexpected stderr: {}",
        second.stderr()
    );

    wait_for_owner(&env.connection(), true);
    let value = zbus::block_on(env.client().get("config.panel.height"))
        .expect("first daemon still serves")
        .value;
    assert_eq!(value, Value::Integer(40));

    first.signal("TERM");
    assert!(first.wait(WAIT_TIMEOUT).success());
}

#[test]
fn sigterm_triggers_graceful_shutdown_and_durable_restart() {
    let env = TestEnv::new("sigterm");
    let mut first = env.spawn(&[]);
    wait_for_owner(&env.connection(), true);

    let options = theos_sessiond::mutation_options(None, false).expect("build options");
    let applied = zbus::block_on(env.client().set(
        "config.panel.height",
        &Value::Integer(61),
        &options,
    ))
    .expect("write non-durable height");
    assert!(!applied.durable);

    first.signal("TERM");
    let status = first.wait(WAIT_TIMEOUT);
    assert!(status.success(), "stderr: {}", first.stderr());
    wait_for_owner(&env.connection(), false);

    let overrides = env.state_dir.join("overrides.json");
    let persisted = fs::read_to_string(&overrides).expect("final flush wrote overrides");
    assert!(persisted.contains("61"), "overrides: {persisted}");

    let mut restarted = env.spawn(&[]);
    wait_for_owner(&env.connection(), true);
    let value = zbus::block_on(env.client().get("config.panel.height"))
        .expect("restarted daemon serves")
        .value;
    assert_eq!(value, Value::Integer(61));

    restarted.signal("TERM");
    assert!(restarted.wait(WAIT_TIMEOUT).success());
}

#[test]
fn sigint_triggers_graceful_shutdown() {
    let env = TestEnv::new("sigint");
    let mut daemon = env.spawn(&[]);
    wait_for_owner(&env.connection(), true);

    daemon.signal("INT");
    let status = daemon.wait(WAIT_TIMEOUT);
    assert!(status.success(), "stderr: {}", daemon.stderr());
    assert!(
        daemon.stderr().contains("SIGINT"),
        "unexpected stderr: {}",
        daemon.stderr()
    );
    wait_for_owner(&env.connection(), false);
}

#[test]
fn startup_failure_is_reported_without_name_acquisition() {
    let env = TestEnv::new("startup-failure");
    let blocked_state = env.root.join("blocked-state");
    fs::write(&blocked_state, b"not a directory").expect("create blocking file");

    let mut daemon = env.spawn_with_state(&[], Some(&blocked_state));
    let status = daemon.wait(WAIT_TIMEOUT);
    assert_eq!(status.code(), Some(i32::from(EXIT_STARTUP)));
    assert!(
        daemon.stderr().contains("cannot start service"),
        "unexpected stderr: {}",
        daemon.stderr()
    );
    wait_for_owner(&env.connection(), false);
}
