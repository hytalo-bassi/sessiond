//! Private-bus tests for hardened request bounds and cache invalidation.

mod common;

use std::fs;

use common::{TestService, register_panel};
use theos_sessiond::Value;
use theos_sessiond::dbus::{
    MANAGER_INTERFACE, MAX_DBUS_REQUEST_BYTES, OBJECT_PATH, SERVICE_NAME, WireMap,
    value_from_variant,
};

fn error_name(error: &zbus::Error) -> String {
    match error {
        zbus::Error::MethodError(name, _, _) => name.to_string(),
        other => other.to_string(),
    }
}

fn height(snapshot: &theos_sessiond::dbus::Snapshot) -> i64 {
    let variant = snapshot
        .data
        .get("config.panel.height")
        .expect("height is in the snapshot");
    match value_from_variant(variant).expect("height decodes") {
        Value::Integer(value) => value,
        other => panic!("unexpected height: {other:?}"),
    }
}

#[test]
fn cached_snapshots_reflect_mutations_and_reloads() {
    let service = TestService::start();
    zbus::block_on(register_panel(&service.connection));
    let client = service.client();

    let initial = zbus::block_on(client.snapshot(&[])).expect("initial snapshot");
    assert_eq!(height(&initial), 32);

    zbus::block_on(client.set("config.panel.height", &Value::Integer(48), &WireMap::new()))
        .expect("mutation applies");
    let mutated = zbus::block_on(client.snapshot(&[])).expect("mutated snapshot");
    assert_eq!(height(&mutated), 48);

    zbus::block_on(client.reset("config.panel.height", &WireMap::new())).expect("reset applies");
    let reset = zbus::block_on(client.snapshot(&[])).expect("reset snapshot");
    assert_eq!(height(&reset), 32);

    fs::write(
        service.paths().user_config(),
        "schema_version: 1\nconfig:\n  panel:\n    height: 64\n",
    )
    .expect("user file is written");
    zbus::block_on(client.reload()).expect("reload applies");
    let reloaded = zbus::block_on(client.snapshot(&[])).expect("reloaded snapshot");
    assert_eq!(height(&reloaded), 64);
}

#[test]
fn oversized_namespace_filters_are_rejected_before_the_worker() {
    let service = TestService::start();
    let names = vec!["x".repeat(MAX_DBUS_REQUEST_BYTES)];
    let error = zbus::block_on(service.connection.call_method(
        Some(SERVICE_NAME),
        OBJECT_PATH,
        Some(MANAGER_INTERFACE),
        "GetSnapshot",
        &(names,),
    ))
    .expect_err("oversized filter fails");
    assert_eq!(error_name(&error), "org.theos.Session1.Error.RATE_LIMITED");
}
