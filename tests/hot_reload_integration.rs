//! Private-bus integration tests for architecture §14 hot reload.
//!
//! Each test starts its own daemon and bus. Signal streams are installed before
//! files are changed, and a bounded channel bridge gives deterministic timeouts
//! without polling the daemon.

mod common;

use std::fs;
use std::num::NonZeroUsize;
use std::sync::mpsc::{self, Receiver};
use std::thread;
use std::time::Duration;

use common::{TestService, register_panel, set_panel_height};
use futures_util::StreamExt;
use theos_sessiond::dbus::{CONFIG_INTERFACE, OBJECT_PATH, SERVICE_NAME};
use theos_sessiond::limits::HOT_RELOAD_DEBOUNCE;
use zbus::message::Type;
use zbus::{Connection, MatchRule, Message, MessageStream};

/// Generous enough for private-bus startup and one debounced reload.
const SIGNAL_TIMEOUT: Duration = Duration::from_secs(5);
/// Longer than one debounce window so a missed duplicate reload is observable.
const QUIET_TIMEOUT: Duration = Duration::from_millis(900);

fn signal_receiver(connection: &Connection, member: &'static str) -> Receiver<Message> {
    let (sender, receiver) = mpsc::sync_channel(32);
    let (ready_sender, ready_receiver) = mpsc::sync_channel(1);
    let connection = connection.clone();
    thread::spawn(move || {
        zbus::block_on(async {
            let rule = MatchRule::builder()
                .msg_type(Type::Signal)
                .sender(SERVICE_NAME)
                .path(OBJECT_PATH)
                .interface(CONFIG_INTERFACE)
                .member(member)
                .build()
                .expect("valid signal rule");
            let capacity = NonZeroUsize::new(32).expect("nonzero signal queue");
            let mut stream = MessageStream::for_match_rule(rule, &connection, Some(capacity))
                .await
                .expect("signal stream");
            let _ = ready_sender.send(());
            while let Some(message) = stream.next().await {
                let Ok(message) = message else {
                    break;
                };
                if sender.send(message).is_err() {
                    break;
                }
            }
        });
    });
    ready_receiver
        .recv_timeout(SIGNAL_TIMEOUT)
        .expect("signal subscription becomes ready");
    receiver
}

fn next_reloaded(receiver: &Receiver<Message>) -> (u64, Vec<String>, Vec<String>) {
    let message = receiver
        .recv_timeout(SIGNAL_TIMEOUT)
        .expect("ConfigReloaded signal arrives");
    message
        .body()
        .deserialize()
        .expect("ConfigReloaded body decodes")
}

fn next_failed(receiver: &Receiver<Message>) -> String {
    let message = receiver
        .recv_timeout(SIGNAL_TIMEOUT)
        .expect("ConfigReloadFailed signal arrives");
    let (code, _): (String, String) = message.body().deserialize().expect("failure body decodes");
    code
}

fn assert_quiet(receiver: &Receiver<Message>, context: &str) {
    assert!(
        receiver.recv_timeout(QUIET_TIMEOUT).is_err(),
        "unexpected reload signal: {context}"
    );
}

fn config_file(service: &TestService) -> std::path::PathBuf {
    service.paths().user_config()
}

fn write_config(service: &TestService, height: i64) {
    let contents = format!("schema_version: 1\nconfig:\n  panel:\n    height: {height}\n");
    fs::write(config_file(service), contents).expect("config.yaml is written");
}

fn panel_height(service: &TestService) -> (u64, i64) {
    let read =
        zbus::block_on(service.client().get("config.panel.height")).expect("height is readable");
    let value = match read.value {
        theos_sessiond::Value::Integer(value) => value,
        other => panic!("unexpected height value: {other:?}"),
    };
    (read.revision, value)
}

#[test]
fn watcher_reloads_in_place_edits() {
    let service = TestService::start();
    zbus::block_on(register_panel(&service.connection));
    let reloaded = signal_receiver(&service.connection, "ConfigReloaded");

    write_config(&service, 40);
    let (revision, namespaces, shadowed) = next_reloaded(&reloaded);

    assert!(revision > 0);
    assert!(namespaces.contains(&"config.panel".to_string()));
    assert!(shadowed.is_empty());
    assert_eq!(panel_height(&service).1, 40);
}

#[test]
fn watcher_reloads_atomic_replacements() {
    let service = TestService::start();
    zbus::block_on(register_panel(&service.connection));
    let reloaded = signal_receiver(&service.connection, "ConfigReloaded");

    write_config(&service, 40);
    let (first_revision, _, _) = next_reloaded(&reloaded);

    let temporary = service.root.join("config/config.yaml.tmp");
    fs::write(
        &temporary,
        "schema_version: 1\nconfig:\n  panel:\n    height: 64\n",
    )
    .expect("temporary file is written");
    assert_quiet(&reloaded, "writing a temporary file is not a config change");

    fs::rename(&temporary, config_file(&service)).expect("temporary file replaces config.yaml");
    let (second_revision, _, _) = next_reloaded(&reloaded);

    assert!(second_revision > first_revision);
    assert_eq!(panel_height(&service).1, 64);
}

#[test]
fn rapid_edits_are_debounced() {
    let service = TestService::start();
    zbus::block_on(register_panel(&service.connection));
    let reloaded = signal_receiver(&service.connection, "ConfigReloaded");

    for height in 40..44 {
        write_config(&service, height);
        thread::sleep(HOT_RELOAD_DEBOUNCE / 8);
    }
    let (revision, _, _) = next_reloaded(&reloaded);

    assert_eq!(panel_height(&service), (revision, 43));
    assert_quiet(&reloaded, "rapid edits produce only one reload");
}

#[test]
fn identical_content_is_not_reloaded() {
    let service = TestService::start();
    zbus::block_on(register_panel(&service.connection));
    let reloaded = signal_receiver(&service.connection, "ConfigReloaded");

    write_config(&service, 40);
    next_reloaded(&reloaded);
    let (revision, height) = panel_height(&service);

    write_config(&service, 40);
    assert_quiet(&reloaded, "identical content does not reload");

    assert_eq!(panel_height(&service), (revision, height));
}

#[test]
fn invalid_yaml_keeps_active_configuration() {
    let service = TestService::start();
    zbus::block_on(register_panel(&service.connection));
    let reloaded = signal_receiver(&service.connection, "ConfigReloaded");
    let failed = signal_receiver(&service.connection, "ConfigReloadFailed");

    write_config(&service, 40);
    next_reloaded(&reloaded);
    let (revision, height) = panel_height(&service);

    fs::write(
        config_file(&service),
        "schema_version: 1\nconfig:\n  panel:\n    height: [not-an-int]\n",
    )
    .expect("invalid YAML is written");
    let code = next_failed(&failed);

    assert_eq!(code, "RELOAD_FAILED");
    assert_eq!(panel_height(&service), (revision, height));
    assert_quiet(&reloaded, "an invalid reload emits no ConfigReloaded");
}

#[test]
fn shadowed_user_values_are_reported() {
    let service = TestService::start();
    zbus::block_on(register_panel(&service.connection));
    let override_revision = zbus::block_on(set_panel_height(&service, 48));
    let reloaded = signal_receiver(&service.connection, "ConfigReloaded");

    write_config(&service, 64);
    let (revision, _, shadowed) = next_reloaded(&reloaded);

    assert_eq!(revision, override_revision);
    assert_eq!(shadowed, vec!["config.panel.height".to_string()]);
    assert_eq!(panel_height(&service).1, 48);
}

#[test]
fn deleted_config_reloads_as_empty_layer() {
    let service = TestService::start();
    zbus::block_on(register_panel(&service.connection));
    let reloaded = signal_receiver(&service.connection, "ConfigReloaded");

    write_config(&service, 64);
    next_reloaded(&reloaded);

    fs::remove_file(config_file(&service)).expect("config.yaml is deleted");
    let (revision, _, _) = next_reloaded(&reloaded);

    assert_eq!(panel_height(&service), (revision, 32));
}

#[test]
fn watcher_failure_is_reported_and_recovered() {
    let service = TestService::start();
    zbus::block_on(register_panel(&service.connection));
    let failed = signal_receiver(&service.connection, "ConfigReloadFailed");
    let reloaded = signal_receiver(&service.connection, "ConfigReloaded");
    let config_dir = service.root.join("config");

    fs::remove_dir_all(&config_dir).expect("watched directory is removed");
    assert_eq!(next_failed(&failed), "RELOAD_FAILED");

    fs::create_dir_all(&config_dir).expect("watched directory is recreated");
    write_config(&service, 56);
    let (revision, _, _) = next_reloaded(&reloaded);

    assert_eq!(panel_height(&service), (revision, 56));
}
