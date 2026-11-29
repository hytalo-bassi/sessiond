//! Private-bus tests for Phase 5 synchronization.

mod common;

use common::{PrivateBus, TestService, register_panel, set_panel_height};
use theos_sessiond::SessionClient;
use theos_sessiond::dbus::{CONFIG_INTERFACE, OBJECT_PATH, WireMap};
use theos_sessiond::sync::{SessionSync, SyncEvent};
use theos_sessiond::value::Value;
use zbus::names::BusName;

async fn emit_changed(
    service: &TestService,
    namespace: &str,
    instance_id: &str,
    from: u64,
    to: u64,
    changes: WireMap,
) {
    service
        .daemon()
        .connection()
        .emit_signal(
            None::<BusName>,
            OBJECT_PATH,
            CONFIG_INTERFACE,
            "ConfigChanged",
            &(
                namespace.to_string(),
                instance_id.to_string(),
                from,
                to,
                "test".to_string(),
                changes,
                Vec::<String>::new(),
            ),
        )
        .await
        .expect("test signal is emitted");
}

#[test]
fn snapshot_initialization_buffers_early_signals() {
    zbus::block_on(async {
        let service = TestService::start();
        register_panel(&service.connection).await;

        // Match rules are installed before the snapshot. The mutation happens
        // in that window, so the signal must not be lost even though the
        // snapshot already contains its result.
        let mut sync = SessionSync::subscribe(service.client(), vec!["config.panel".to_string()])
            .await
            .expect("subscribe succeeds");
        set_panel_height(&service, 48).await;
        let event = sync.initialize().await.expect("initialization succeeds");

        assert!(matches!(
            event,
            SyncEvent::Resynchronized { revision, .. } if revision > 0
        ));
        assert_eq!(
            sync.state().get("config.panel.height"),
            Some(&Value::Integer(48))
        );
        assert_eq!(sync.namespaces(), ["config.panel".to_string()]);
    });
}

#[test]
fn revision_chains_detect_gaps_and_resynchronize() {
    zbus::block_on(async {
        let service = TestService::start();
        register_panel(&service.connection).await;
        let mut sync = SessionSync::from_client(service.client(), vec!["config.panel".to_string()])
            .await
            .expect("sync initializes");

        let first = set_panel_height(&service, 48).await;
        let applied = sync.next().await.expect("first change is received");
        assert_eq!(
            applied,
            SyncEvent::Applied {
                namespace: "config.panel".to_string(),
                revision: first,
                paths: vec!["config.panel.height".to_string()],
            }
        );

        // A signal that does not continue the namespace chain must trigger a
        // resync instead of advancing local state.
        let local = sync
            .state()
            .namespace_revision("config.panel")
            .expect("namespace is tracked");
        emit_changed(
            &service,
            "config.panel",
            sync.state().instance_id(),
            0,
            local + 10,
            WireMap::new(),
        )
        .await;
        let recovered = sync.next().await.expect("gap is recovered");
        assert!(matches!(recovered, SyncEvent::Resynchronized { .. }));
        assert_eq!(
            sync.state().get("config.panel.height"),
            Some(&Value::Integer(48))
        );

        // A duplicate must be discarded without hiding the following real
        // event from the same namespace.
        let current = sync
            .state()
            .namespace_revision("config.panel")
            .expect("namespace is tracked");
        emit_changed(
            &service,
            "config.panel",
            sync.state().instance_id(),
            current.saturating_sub(1),
            current,
            WireMap::new(),
        )
        .await;
        let second = set_panel_height(&service, 60).await;
        let applied = sync.next().await.expect("real change follows duplicate");
        assert_eq!(
            applied,
            SyncEvent::Applied {
                namespace: "config.panel".to_string(),
                revision: second,
                paths: vec!["config.panel.height".to_string()],
            }
        );
        assert_eq!(
            sync.state().get("config.panel.height"),
            Some(&Value::Integer(60))
        );
    });
}

#[test]
fn daemon_restart_and_reconnection_recover_state() {
    zbus::block_on(async {
        let mut service = TestService::start();
        register_panel(&service.connection).await;
        let mut sync = SessionSync::from_client(service.client(), vec!["config.panel".to_string()])
            .await
            .expect("sync initializes");
        set_panel_height(&service, 48).await;
        loop {
            if matches!(
                sync.next().await.expect("change is received"),
                SyncEvent::Applied { .. }
            ) {
                break;
            }
        }
        let first_instance = sync.state().instance_id().to_string();

        service.restart().await;
        let unavailable = sync.next().await.expect("name loss is reported");
        assert_eq!(unavailable, SyncEvent::ServiceUnavailable);
        let resynchronized = sync.next().await.expect("new daemon is detected");
        assert!(matches!(resynchronized, SyncEvent::Resynchronized { .. }));
        assert_ne!(sync.state().instance_id(), first_instance);
        assert_eq!(
            sync.state().get("config.panel.height"),
            Some(&Value::Integer(48))
        );

        // Closing the connection ends the signal streams. A synchronizing
        // client reconnects from the explicit private-bus address and installs
        // fresh match rules without polling.
        sync.set_bus_address(service.bus.address.clone());
        sync.client()
            .connection()
            .clone()
            .close()
            .await
            .expect("connection closes");
        let reconnected = sync.next().await.expect("stream end is recovered");
        assert!(matches!(reconnected, SyncEvent::Reconnected { .. }));
        assert_eq!(
            sync.state().get("config.panel.height"),
            Some(&Value::Integer(48))
        );
    });
}

#[test]
fn session_sync_rejects_invalid_watch_namespaces() {
    zbus::block_on(async {
        let bus = PrivateBus::start();
        let connection = bus.connect();
        let client = SessionClient::from_connection(connection);
        let result = SessionSync::subscribe(client, vec!["bad..namespace".to_string()]).await;
        let error = match result {
            Ok(_) => panic!("invalid namespace was accepted"),
            Err(error) => error,
        };
        assert_eq!(
            error.code(),
            theos_sessiond::ErrorCode::InvalidValue.as_str()
        );
    });
}
