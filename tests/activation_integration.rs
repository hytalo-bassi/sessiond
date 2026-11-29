//! Real-process D-Bus activation tests.
//!
//! These tests start a private session bus with a `servicedir`, install generated
//! D-Bus service files on it, and let the bus launch the actual binaries. This
//! verifies on-demand startup, activation failures, duplicate-owner behavior,
//! and reactivation without depending on a desktop session.

mod common;

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use common::wait_for_owner;
use theos_sessiond::daemon::EXIT_NAME_TAKEN;
use theos_sessiond::dbus::SERVICE_NAME;
use theos_sessiond::serialization::encode_schema;
use theos_sessiond::{SessionClient, Value};
use zbus::Connection;
use zbus::connection::Builder as ConnectionBuilder;
use zbus::fdo;
use zbus::names::BusName;

const DAEMON_BINARY: &str = env!("CARGO_BIN_EXE_theos-sessiond");
const CTL_BINARY: &str = env!("CARGO_BIN_EXE_theosctl");
const WAIT_TIMEOUT: Duration = Duration::from_secs(5);
const PANEL_CONFIG: &str = "schema_version: 1\nconfig:\n  panel:\n    height: 40\n";

static NEXT_ID: AtomicU64 = AtomicU64::new(0);

/// A private bus that can activate services from its `servicedir`.
struct ActivationBus {
    address: String,
    pid: u32,
    services_dir: PathBuf,
}

impl ActivationBus {
    fn start(root: &Path, config_home: &Path, state_home: &Path) -> Self {
        let services_dir = root.join("dbus-services");
        fs::create_dir_all(&services_dir).expect("create D-Bus service directory");
        let config = root.join("bus.conf");
        fs::write(
            &config,
            format!(
                r#"<!DOCTYPE busconfig PUBLIC "-//freedesktop//DTD D-BUS Bus Configuration 1.0//EN"
 "http://www.freedesktop.org/standards/dbus/1.0/busconfig.dtd">
<busconfig>
  <type>session</type>
  <listen>unix:tmpdir=/tmp</listen>
  <servicedir>{}</servicedir>
  <policy context="default">
    <allow user="*"/>
    <allow own="*"/>
    <allow send_destination="*" eavesdrop="true"/>
    <allow receive_sender="*" eavesdrop="true"/>
  </policy>
</busconfig>
"#,
                services_dir.display()
            ),
        )
        .expect("write private bus configuration");

        // Activated processes inherit the bus daemon's environment, so the
        // same XDG paths must be visible to the bus and to its clients.
        let output = Command::new("dbus-daemon")
            .arg("--config-file")
            .arg(&config)
            .args(["--fork", "--print-address", "--print-pid"])
            .env("HOME", root)
            .env("XDG_CONFIG_HOME", config_home)
            .env("XDG_STATE_HOME", state_home)
            .output()
            .expect("dbus-daemon must be installed for activation tests");
        assert!(
            output.status.success(),
            "dbus-daemon failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );

        let stdout = String::from_utf8(output.stdout).expect("bus metadata is UTF-8");
        let mut lines = stdout.lines();
        let address = lines.next().expect("bus prints an address").to_string();
        let pid = lines
            .next()
            .expect("bus prints a pid")
            .trim()
            .parse::<u32>()
            .expect("valid bus pid");
        Self {
            address,
            pid,
            services_dir,
        }
    }

    fn install_service(&self, exec: &str) {
        fs::write(
            self.services_dir.join(format!("{SERVICE_NAME}.service")),
            format!(
                "[D-BUS Service]\nName={SERVICE_NAME}\nExec={exec}\nSystemdService=theos-sessiond.service\n"
            ),
        )
        .expect("install D-Bus service file");
    }

    fn connection(&self) -> Connection {
        zbus::block_on(ConnectionBuilder::address(self.address.as_str()).build())
            .expect("client connects to private bus")
    }
}

impl Drop for ActivationBus {
    fn drop(&mut self) {
        let _ = Command::new("kill").arg(self.pid.to_string()).status();
    }
}

struct ActivationEnv {
    bus: ActivationBus,
    root: PathBuf,
    config_home: PathBuf,
    state_home: PathBuf,
    schema_dir: PathBuf,
}

impl ActivationEnv {
    fn new() -> Self {
        Self::with_state_override(None)
    }

    fn with_state_override(state_home: Option<PathBuf>) -> Self {
        let root = std::env::temp_dir().join(format!(
            "theos-activation-{}-{}",
            std::process::id(),
            NEXT_ID.fetch_add(1, Ordering::Relaxed)
        ));
        let config_home = root.join("config-home");
        let config_dir = config_home.join("theos");
        let schema_dir = root.join("schemas");
        fs::create_dir_all(&config_dir).expect("create config directory");
        fs::create_dir_all(&schema_dir).expect("create system schema directory");
        fs::write(config_dir.join("config.yaml"), PANEL_CONFIG).expect("write config.yaml");
        fs::write(
            schema_dir.join("config.panel.json"),
            encode_schema(&common::panel_schema()).expect("schema encodes"),
        )
        .expect("write system schema");

        let state_home = match state_home {
            Some(path) => path,
            None => {
                let path = root.join("state-home");
                fs::create_dir_all(path.join("theos")).expect("create state directory");
                path
            }
        };
        let bus = ActivationBus::start(&root, &config_home, &state_home);
        Self {
            bus,
            root,
            config_home,
            state_home,
            schema_dir,
        }
    }

    fn daemon_exec(&self) -> String {
        format!(
            "{} --system-schema-dir {}",
            DAEMON_BINARY,
            self.schema_dir.display()
        )
    }

    fn client(&self) -> SessionClient {
        SessionClient::from_connection(self.bus.connection())
    }

    fn command<'a>(&self, command: &'a mut Command) -> &'a mut Command {
        command
            .env("DBUS_SESSION_BUS_ADDRESS", &self.bus.address)
            .env("HOME", &self.root)
            .env("XDG_CONFIG_HOME", &self.config_home)
            .env("XDG_STATE_HOME", &self.state_home)
    }

    /// Installs a service whose `Exec` counts activations before starting the daemon.
    fn install_counting_service(&self, count_path: &Path) {
        let wrapper = self.root.join("counting-daemon.sh");
        fs::write(
            &wrapper,
            format!(
                "#!/bin/sh\nprintf 'x\\n' >> \"{}\"\nexec \"{}\" --system-schema-dir \"{}\"\n",
                count_path.display(),
                DAEMON_BINARY,
                self.schema_dir.display()
            ),
        )
        .expect("write counting wrapper");
        let mut permissions = fs::metadata(&wrapper).expect("stat wrapper").permissions();
        permissions.set_mode(0o755);
        fs::set_permissions(&wrapper, permissions).expect("make wrapper executable");
        self.bus.install_service(&wrapper.display().to_string());
    }

    fn shutdown_owner(&self, pid: u32) {
        let status = Command::new("kill")
            .args(["-s", "TERM", &pid.to_string()])
            .status()
            .expect("send SIGTERM to activated daemon");
        assert!(status.success(), "kill -TERM {pid} failed");
        wait_for_owner(&self.bus.connection(), false);
    }
}

impl Drop for ActivationEnv {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Owner {
    unique_name: String,
    pid: u32,
}

fn owner_info(connection: &Connection) -> Option<Owner> {
    let name = BusName::try_from(SERVICE_NAME).ok()?;
    zbus::block_on(async {
        let proxy = fdo::DBusProxy::new(connection).await.ok()?;
        let unique = proxy.get_name_owner(name).await.ok()?;
        let unique_name = BusName::try_from(unique.as_str()).ok()?;
        let pid = proxy
            .get_connection_unix_process_id(unique_name)
            .await
            .ok()?;
        Some(Owner {
            unique_name: unique.to_string(),
            pid,
        })
    })
}

fn activation_count(path: &Path) -> usize {
    fs::read_to_string(path)
        .map(|text| text.lines().count())
        .unwrap_or(0)
}

fn wait_for_activation_count(path: &Path, expected: usize) {
    let deadline = Instant::now() + WAIT_TIMEOUT;
    while Instant::now() < deadline {
        if activation_count(path) == expected {
            return;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    panic!("activation count did not reach {expected}");
}

fn duplicate_daemon_output(env: &ActivationEnv) -> Output {
    let mut command = Command::new(DAEMON_BINARY);
    env.command(&mut command)
        .output()
        .expect("run duplicate daemon")
}

#[test]
fn theosctl_get_triggers_activation() {
    let env = ActivationEnv::new();
    env.bus.install_service(&env.daemon_exec());
    wait_for_owner(&env.bus.connection(), false);

    let output = env
        .command(Command::new(CTL_BINARY).args(["get", "config.panel.height"]))
        .output()
        .expect("run theosctl get");
    assert!(
        output.status.success(),
        "theosctl failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&output.stdout).trim(), "40");

    wait_for_owner(&env.bus.connection(), true);
    let owner = owner_info(&env.bus.connection()).expect("activated daemon has an owner");
    env.shutdown_owner(owner.pid);
}

#[test]
fn duplicate_owner_prevents_second_activation() {
    let env = ActivationEnv::new();
    let count_path = env.root.join("activations");
    env.install_counting_service(&count_path);
    let client = env.client();

    let first = zbus::block_on(client.get("config.panel.height")).expect("first read");
    assert_eq!(first.value, Value::Integer(40));
    wait_for_owner(&env.bus.connection(), true);
    let owner = owner_info(&env.bus.connection()).expect("activated daemon has an owner");
    wait_for_activation_count(&count_path, 1);

    let second = zbus::block_on(client.get("config.panel.height")).expect("second read");
    assert_eq!(second.value, Value::Integer(40));
    assert_eq!(activation_count(&count_path), 1);
    assert_eq!(owner_info(&env.bus.connection()), Some(owner.clone()));

    let duplicate = duplicate_daemon_output(&env);
    assert_eq!(duplicate.status.code(), Some(i32::from(EXIT_NAME_TAKEN)));
    assert_eq!(activation_count(&count_path), 1);

    env.shutdown_owner(owner.pid);
}

#[test]
fn activation_failure_does_not_publish_the_service() {
    let blocked_state = std::env::temp_dir().join(format!(
        "theos-activation-blocked-{}-{}",
        std::process::id(),
        NEXT_ID.fetch_add(1, Ordering::Relaxed)
    ));
    fs::write(&blocked_state, b"not a directory").expect("create blocking file");

    let env = ActivationEnv::with_state_override(Some(blocked_state.clone()));
    env.bus.install_service(&env.daemon_exec());
    let client = env.client();

    let result = zbus::block_on(client.get("config.panel.height"));
    assert!(result.is_err(), "activation failure must be reported");
    wait_for_owner(&env.bus.connection(), false);
    drop(env);
    let _ = fs::remove_file(blocked_state);
}

#[test]
fn activated_daemon_can_exit_and_be_activated_again() {
    let env = ActivationEnv::new();
    env.bus.install_service(&env.daemon_exec());
    let client = env.client();

    let initial = zbus::block_on(client.get("config.panel.height")).expect("first activation");
    assert_eq!(initial.value, Value::Integer(40));
    let first_owner = owner_info(&env.bus.connection()).expect("first owner");

    let options = theos_sessiond::mutation_options(None, false).expect("build options");
    let applied = zbus::block_on(client.set("config.panel.height", &Value::Integer(64), &options))
        .expect("write height");
    assert!(!applied.durable);

    env.shutdown_owner(first_owner.pid);

    let restored = zbus::block_on(client.get("config.panel.height")).expect("second activation");
    assert_eq!(restored.value, Value::Integer(64));
    let second_owner = owner_info(&env.bus.connection()).expect("second owner");
    assert_ne!(second_owner.unique_name, first_owner.unique_name);
    assert_ne!(second_owner.pid, first_owner.pid);

    env.shutdown_owner(second_owner.pid);
}
