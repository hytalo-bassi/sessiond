//! Cross-phase workflow tests spanning engine, persistence, D-Bus, CLI and sync.

mod common;

use std::io::Read;
use std::process::{Command, ExitStatus, Stdio};
use std::time::{Duration, Instant};

use common::{TestService, register_panel, register_panel_in_engine};
use serde_json::Value as JsonValue;
use theos_sessiond::dbus::SessionClient;
use theos_sessiond::sync::{SessionSync, SyncEvent};
use theos_sessiond::value::Value;
use theos_sessiond::{ConfigPath, ConfigStore, Engine, MutationOptions};

fn cli(service: &TestService, args: &[&str]) -> JsonValue {
    let mut child = Command::new(env!("CARGO_BIN_EXE_theosctl"))
        .env("DBUS_SESSION_BUS_ADDRESS", &service.bus.address)
        .args(args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("theosctl runs");
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        match child.try_wait().expect("child status is available") {
            Some(_) => break,
            None if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(10));
            }
            None => {
                let _ = child.kill();
                panic!("theosctl {args:?} timed out");
            }
        }
    }
    let mut stdout = Vec::new();
    let mut stderr = Vec::new();
    child
        .stdout
        .take()
        .expect("stdout pipe")
        .read_to_end(&mut stdout)
        .expect("read stdout");
    child
        .stderr
        .take()
        .expect("stderr pipe")
        .read_to_end(&mut stderr)
        .expect("read stderr");
    let status = child.wait().expect("child exits");
    assert!(
        status.success(),
        "theosctl {args:?} failed: {}",
        String::from_utf8_lossy(&stderr)
    );
    serde_json::from_slice(&stdout).expect("CLI emits JSON")
}

fn cli_raw(args: &[&str]) -> (ExitStatus, String, String) {
    let output = Command::new(env!("CARGO_BIN_EXE_theosctl"))
        .args(args)
        .output()
        .expect("theosctl runs");
    (
        output.status,
        String::from_utf8_lossy(&output.stdout).into_owned(),
        String::from_utf8_lossy(&output.stderr).into_owned(),
    )
}

#[test]
fn cli_help_and_usage_errors_are_deterministic() {
    for topic in [
        None,
        Some("get"),
        Some("set"),
        Some("reset"),
        Some("schema"),
        Some("config"),
        Some("status"),
        Some("watch"),
        Some("help"),
        Some("version"),
        Some("unknown"),
    ] {
        let mut args = vec!["help"];
        if let Some(topic) = topic {
            args.push(topic);
        }
        let (status, stdout, stderr) = cli_raw(&args);
        assert!(status.success(), "{args:?}: {stderr}");
        assert!(stdout.contains("Usage"), "{args:?}: {stdout:?}");
    }

    let (status, _, stderr) = cli_raw(&[]);
    assert_eq!(status.code(), Some(2));
    assert!(stderr.contains("missing command"));

    for args in [
        vec!["unknown"],
        vec!["--bad"],
        vec!["--expected-revision"],
        vec![
            "set",
            "config.panel.height",
            "48",
            "--expected-revision",
            "x",
        ],
        vec!["set", "config.panel.height", "json:{"],
        vec!["get", "bad..path"],
        vec!["schema", "show", "bad..namespace"],
        vec!["status", "extra"],
    ] {
        let (status, _, stderr) = cli_raw(&args);
        assert_eq!(status.code(), Some(2), "{args:?}");
        assert!(!stderr.is_empty(), "{args:?}");
    }
}

#[test]
fn engine_no_op_does_not_create_a_revision() {
    let mut engine = Engine::new();
    register_panel_in_engine(&mut engine);
    let path = ConfigPath::parse("config.panel.height").expect("valid path");

    let first = engine
        .set(path.clone(), Value::Integer(48), MutationOptions::default())
        .expect("first mutation succeeds");
    let no_op = engine
        .set(path, Value::Integer(48), MutationOptions::default())
        .expect("no-op succeeds");

    assert_eq!(no_op.revision, first.revision);
    assert!(no_op.events.is_empty());
}

#[test]
fn full_workflow_is_consistent_across_all_phases() {
    let service = TestService::start();
    zbus::block_on(register_panel(&service.connection));

    let mut sync = zbus::block_on(SessionSync::from_client(
        SessionClient::from_connection(service.connection.clone()),
        vec!["config.panel".to_string()],
    ))
    .expect("synchronization initializes");

    let status = cli(&service, &["--json", "status"]);
    assert_eq!(status["command"], "status");
    assert_eq!(status["instance_id"], sync.state().instance_id());

    let schema = cli(&service, &["--json", "schema", "show", "config.panel"]);
    assert_eq!(schema["command"], "schema_show");
    assert_eq!(schema["namespace"], "config.panel");

    let set = cli(
        &service,
        &[
            "--json",
            "set",
            "config.panel.height",
            "60",
            "--wait-durable",
        ],
    );
    assert_eq!(set["command"], "set");
    assert_eq!(set["durable"], true);
    let revision = set["revision"].as_u64().expect("numeric revision");

    let applied = zbus::block_on(sync.next()).expect("CLI mutation is observed");
    assert_eq!(
        applied,
        SyncEvent::Applied {
            namespace: "config.panel".to_string(),
            revision,
            paths: vec!["config.panel.height".to_string()],
        }
    );
    assert_eq!(
        sync.state().get("config.panel.height"),
        Some(&Value::Integer(60))
    );

    let read = cli(&service, &["--json", "get", "config.panel.height"]);
    assert_eq!(read["value"], 60);
    assert_eq!(read["revision"], revision);

    let flush = cli(&service, &["--json", "config", "flush"]);
    assert_eq!(flush["command"], "config_flush");
    assert!(flush["durable_revision"].as_u64().unwrap_or(0) >= revision);

    // A fresh store load proves the override was really persisted rather
    // than merely reported as durable by the IPC layer.
    let (store, _) = ConfigStore::open(service.paths()).expect("store reloads");
    let path = ConfigPath::parse("config.panel.height").expect("valid path");
    assert_eq!(store.engine().get(&path), Some(&Value::Integer(60)));
    assert_eq!(store.durable_revision(), store.engine().revision());
}
