//! Client-side synchronization with the D-Bus service.
//!
//! This module implements architecture §10. A client installs match rules
//! before requesting a snapshot, buffers the signals that arrive in that
//! window, and then applies events only when their namespace revision chain is
//! intact. Any inconsistency triggers a new snapshot while the match rules
//! remain installed. No polling, file access or local validation is involved.

use std::collections::{BTreeMap, VecDeque};

use futures_util::{FutureExt, StreamExt, stream::BoxStream};
use zbus::message::{Message, Type};
use zbus::{MatchRule, MessageStream};

use crate::dbus::{
    ClientError, ConfigChange, SERVICE_NAME, SessionClient, Snapshot, WireMap, value_from_variant,
};
use crate::error::ErrorCode;
use crate::limits::{
    MAX_SYNC_BUFFERED_EVENTS, MAX_SYNC_RECONNECT_ATTEMPTS, MAX_SYNC_RESYNC_ATTEMPTS,
    SYNC_MATCH_QUEUE_SIZE,
};
use crate::path::{ConfigPath, Namespace};
use crate::value::Value;

const DBUS_SERVICE_NAME: &str = "org.freedesktop.DBus";
const DBUS_OBJECT_PATH: &str = "/org/freedesktop/DBus";
const DBUS_INTERFACE: &str = "org.freedesktop.DBus";
const NAME_OWNER_CHANGED: &str = "NameOwnerChanged";

/// Result of applying one event to the local state.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ApplyResult {
    /// The event advanced one namespace chain.
    Applied {
        namespace: String,
        revision: u64,
        paths: Vec<String>,
    },
    /// The event is already contained in the installed snapshot.
    Duplicate,
    /// The event belongs to another daemon lifetime.
    InstanceChanged,
    /// The event does not continue this namespace's revision chain.
    Gap {
        namespace: String,
        expected: u64,
        found: u64,
    },
}

/// Observable output of the synchronization session.
#[derive(Clone, Debug, PartialEq)]
pub enum SyncEvent {
    /// A valid event was applied to the cached state.
    Applied {
        namespace: String,
        revision: u64,
        paths: Vec<String>,
    },
    /// A fresh snapshot replaced the cached state.
    Resynchronized { instance_id: String, revision: u64 },
    /// The service name currently has no owner.
    ServiceUnavailable,
    /// The bus connection was re-established and state was resynchronized.
    Reconnected { instance_id: String, revision: u64 },
}

/// Local view of effective configuration, built only from service data.
#[derive(Clone, Debug, PartialEq)]
pub struct SyncState {
    instance_id: String,
    revision: u64,
    namespace_revisions: BTreeMap<String, u64>,
    data: BTreeMap<String, Value>,
}

impl SyncState {
    /// Decodes a service snapshot into a local state.
    ///
    /// Fails with `INVALID_VALUE` if the service returns an undecodable variant;
    /// such a snapshot must not be installed.
    pub fn from_snapshot(snapshot: Snapshot) -> Result<Self, ClientError> {
        let mut data = BTreeMap::new();
        for (path, variant) in snapshot.data {
            let value = value_from_variant(&variant)?;
            data.insert(path, value);
        }
        Ok(Self {
            instance_id: snapshot.instance_id,
            revision: snapshot.revision,
            namespace_revisions: snapshot.namespace_revisions,
            data,
        })
    }

    /// Returns the daemon instance represented by this state.
    pub fn instance_id(&self) -> &str {
        &self.instance_id
    }

    /// Returns the global revision of this state.
    pub fn revision(&self) -> u64 {
        self.revision
    }

    /// Returns the last-changed revision of a namespace, if it is known.
    pub fn namespace_revision(&self, namespace: &str) -> Option<u64> {
        self.namespace_revisions.get(namespace).copied()
    }

    /// Returns one effective value by full configuration path.
    pub fn get(&self, path: &str) -> Option<&Value> {
        self.data.get(path)
    }

    /// Applies one event if it continues the namespace's revision chain.
    ///
    /// A duplicate never advances state. An instance change or revision gap
    /// leaves the state untouched so the caller can resynchronize safely.
    pub fn apply(&mut self, change: &ConfigChange) -> Result<ApplyResult, ClientError> {
        if change.instance_id != self.instance_id {
            return Ok(ApplyResult::InstanceChanged);
        }
        let local = self
            .namespace_revisions
            .get(&change.namespace)
            .copied()
            .unwrap_or(0);
        if change.to_revision <= local {
            return Ok(ApplyResult::Duplicate);
        }
        if change.from_revision != local {
            return Ok(ApplyResult::Gap {
                namespace: change.namespace.clone(),
                expected: local,
                found: change.from_revision,
            });
        }

        let mut paths = Vec::new();
        for (path, variant) in &change.changes {
            validate_event_path(path, &change.namespace)?;
            let value = value_from_variant(variant)?;
            self.data.insert(path.clone(), value);
            paths.push(path.clone());
        }
        for path in &change.removed {
            validate_event_path(path, &change.namespace)?;
            self.data.remove(path);
            paths.push(path.clone());
        }

        self.namespace_revisions
            .insert(change.namespace.clone(), change.to_revision);
        self.revision = self.revision.max(change.to_revision);
        Ok(ApplyResult::Applied {
            namespace: change.namespace.clone(),
            revision: change.to_revision,
            paths,
        })
    }
}

fn validate_event_path(path: &str, namespace: &str) -> Result<(), ClientError> {
    let parsed = ConfigPath::parse(path).map_err(ClientError::from)?;
    let parsed_namespace = parsed.namespace().map_err(ClientError::from)?;
    if parsed_namespace.as_str() != namespace {
        return Err(ClientError::new(
            ErrorCode::InvalidValue.as_str(),
            format!("event path {path} is outside namespace {namespace}"),
        ));
    }
    Ok(())
}

/// Bounded queue for events received before a snapshot is installed.
#[derive(Clone, Debug)]
pub struct EventBuffer {
    events: VecDeque<ConfigChange>,
    capacity: usize,
    overflowed: bool,
}

impl EventBuffer {
    /// Creates an empty buffer with the given capacity.
    pub fn new(capacity: usize) -> Self {
        Self {
            events: VecDeque::new(),
            capacity,
            overflowed: false,
        }
    }

    /// Adds one event.
    ///
    /// Returns `false` and marks the buffer as overflowed when it is full. The
    /// caller must resynchronize instead of applying an incomplete sequence.
    pub fn push(&mut self, event: ConfigChange) -> bool {
        if self.events.len() >= self.capacity {
            self.overflowed = true;
            return false;
        }
        self.events.push_back(event);
        true
    }

    /// Returns true when an event was rejected because the buffer was full.
    pub fn overflowed(&self) -> bool {
        self.overflowed
    }

    /// Removes and returns all buffered events in arrival order.
    pub fn drain(&mut self) -> Vec<ConfigChange> {
        let drained = self.events.drain(..).collect();
        self.overflowed = false;
        drained
    }

    /// Returns the number of buffered events.
    pub fn len(&self) -> usize {
        self.events.len()
    }

    /// Returns true when no events are buffered.
    pub fn is_empty(&self) -> bool {
        self.events.is_empty()
    }
}

/// Bounded counter for consecutive recovery attempts.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RetryBudget {
    remaining: usize,
    limit: usize,
}

impl RetryBudget {
    /// Creates a full budget.
    pub fn new(limit: usize) -> Self {
        Self {
            remaining: limit,
            limit,
        }
    }

    /// Consumes one attempt, returning false when the budget is exhausted.
    pub fn take(&mut self) -> bool {
        if self.remaining == 0 {
            return false;
        }
        self.remaining -= 1;
        true
    }

    /// Returns the configured limit.
    pub fn limit(&self) -> usize {
        self.limit
    }

    /// Returns true when no attempts remain.
    pub fn exhausted(&self) -> bool {
        self.remaining == 0
    }

    /// Restores the full budget after a successful recovery.
    pub fn reset(&mut self) {
        self.remaining = self.limit;
    }
}

#[derive(Clone, Debug, PartialEq)]
enum SyncInput {
    Config(ConfigChange),
    Malformed(ClientError),
    OwnerChanged { new_owner: String },
    Ignored,
    BufferOverflow,
    StreamEnded,
}

fn decode_config(message: Message) -> SyncInput {
    match ConfigChange::from_message(&message) {
        Ok(change) => SyncInput::Config(change),
        Err(error) => SyncInput::Malformed(error),
    }
}

fn decode_owner(message: Message) -> SyncInput {
    match message.body().deserialize::<(String, String, String)>() {
        Ok((name, _, new_owner)) if name == SERVICE_NAME => SyncInput::OwnerChanged { new_owner },
        Ok(_) => SyncInput::Ignored,
        Err(error) => {
            SyncInput::Malformed(ClientError::new("SERVICE_UNAVAILABLE", error.to_string()))
        }
    }
}

fn config_stream(stream: MessageStream) -> BoxStream<'static, SyncInput> {
    stream
        .map(|result| match result {
            Ok(message) => decode_config(message),
            Err(error) => SyncInput::Malformed(ClientError::from(error)),
        })
        .chain(futures_util::stream::once(async { SyncInput::StreamEnded }))
        .boxed()
}

fn owner_stream(stream: MessageStream) -> BoxStream<'static, SyncInput> {
    stream
        .map(|result| match result {
            Ok(message) => decode_owner(message),
            Err(error) => SyncInput::Malformed(ClientError::from(error)),
        })
        .chain(futures_util::stream::once(async { SyncInput::StreamEnded }))
        .boxed()
}

fn validate_namespaces(namespaces: &[String]) -> Result<(), ClientError> {
    for namespace in namespaces {
        Namespace::parse(namespace).map_err(ClientError::from)?;
    }
    Ok(())
}

async fn live_stream(
    client: &SessionClient,
    namespaces: &[String],
) -> Result<BoxStream<'static, SyncInput>, ClientError> {
    validate_namespaces(namespaces)?;
    let mut streams: Vec<BoxStream<'static, SyncInput>> = if namespaces.is_empty() {
        vec![config_stream(client.watch_config_changed(None).await?)]
    } else {
        let mut configured = Vec::with_capacity(namespaces.len());
        for namespace in namespaces {
            configured.push(config_stream(
                client.watch_config_changed(Some(namespace)).await?,
            ));
        }
        configured
    };

    let rule = MatchRule::builder()
        .msg_type(Type::Signal)
        .sender(DBUS_SERVICE_NAME)
        .path(DBUS_OBJECT_PATH)
        .interface(DBUS_INTERFACE)
        .member(NAME_OWNER_CHANGED)
        .arg(0, SERVICE_NAME)
        .build()?;
    let owner =
        MessageStream::for_match_rule(rule, client.connection(), Some(SYNC_MATCH_QUEUE_SIZE))
            .await?;
    streams.push(owner_stream(owner));
    Ok(futures_util::stream::select_all(streams).boxed())
}

/// Drains inputs that are already queued without waiting for a new signal.
fn drain_ready(stream: &mut BoxStream<'static, SyncInput>) -> Vec<SyncInput> {
    let mut inputs = Vec::new();
    loop {
        match stream.next().now_or_never() {
            Some(Some(input)) => {
                if inputs.len() >= MAX_SYNC_BUFFERED_EVENTS {
                    inputs.push(SyncInput::BufferOverflow);
                    break;
                }
                inputs.push(input);
            }
            Some(None) => {
                inputs.push(SyncInput::StreamEnded);
                break;
            }
            None => break,
        }
    }
    inputs
}

/// A synchronizing client session.
///
/// The match rules are installed before the first snapshot and are not removed
/// during resynchronization. Every public operation is event-driven: waiting
/// only happens in [`SessionSync::next`] on D-Bus signals.
pub struct SessionSync {
    client: SessionClient,
    namespaces: Vec<String>,
    state: SyncState,
    live: Option<BoxStream<'static, SyncInput>>,
    bus_address: Option<String>,
    resync_budget: RetryBudget,
    reconnect_budget: RetryBudget,
}

impl SessionSync {
    /// Connects to the session bus, installs match rules and takes a snapshot.
    pub async fn connect(namespaces: Vec<String>) -> Result<Self, ClientError> {
        let client = SessionClient::connect().await?;
        Self::from_client(client, namespaces).await
    }

    /// Installs match rules on an existing connection without taking a snapshot.
    ///
    /// This split makes the race-free initialization order explicit: callers
    /// may subscribe first, then trigger changes, then call [`Self::initialize`].
    pub async fn subscribe(
        client: SessionClient,
        namespaces: Vec<String>,
    ) -> Result<Self, ClientError> {
        let live = live_stream(&client, &namespaces).await?;
        Ok(Self {
            client,
            namespaces,
            state: SyncState {
                instance_id: String::new(),
                revision: 0,
                namespace_revisions: BTreeMap::new(),
                data: BTreeMap::new(),
            },
            live: Some(live),
            bus_address: None,
            resync_budget: RetryBudget::new(MAX_SYNC_RESYNC_ATTEMPTS),
            reconnect_budget: RetryBudget::new(MAX_SYNC_RECONNECT_ATTEMPTS),
        })
    }

    /// Takes the initial snapshot and applies events buffered since subscribe.
    pub async fn initialize(&mut self) -> Result<SyncEvent, ClientError> {
        self.refresh().await?;
        Ok(self.resynchronized_event())
    }

    /// Subscribes and initializes in one step.
    pub async fn from_client(
        client: SessionClient,
        namespaces: Vec<String>,
    ) -> Result<Self, ClientError> {
        let mut session = Self::subscribe(client, namespaces).await?;
        session.initialize().await?;
        Ok(session)
    }

    /// Returns the currently installed state.
    pub fn state(&self) -> &SyncState {
        &self.state
    }

    /// Returns the connection used by this session.
    pub fn client(&self) -> &SessionClient {
        &self.client
    }

    /// Sets the bus address used for reconnection.
    ///
    /// Clients on the session bus need not call this. Private-bus clients must
    /// provide their address so recovery does not depend on process-wide
    /// environment variables.
    pub fn set_bus_address(&mut self, address: impl Into<String>) {
        self.bus_address = Some(address.into());
    }

    /// Returns the namespaces watched by this session.
    pub fn namespaces(&self) -> &[String] {
        &self.namespaces
    }

    /// Waits for the next observable synchronization event.
    ///
    /// Invalid events trigger resynchronization without being reported as
    /// applied changes. A service that disappears is reported as
    /// [`SyncEvent::ServiceUnavailable`]; its reappearance is detected through
    /// `NameOwnerChanged` and resynchronizes automatically.
    pub async fn next(&mut self) -> Result<SyncEvent, ClientError> {
        loop {
            if self.live.is_none() {
                self.reconnect().await?;
            }
            let Some(stream) = self.live.as_mut() else {
                return Err(ClientError::new(
                    "SYNC_RECONNECT_FAILED",
                    "no signal stream is installed",
                ));
            };
            let Some(input) = stream.next().await else {
                self.live = None;
                self.reconnect().await?;
                return Ok(self.reconnected_event());
            };
            match input {
                SyncInput::Config(change) => match self.state.apply(&change)? {
                    ApplyResult::Applied {
                        namespace,
                        revision,
                        paths,
                    } => {
                        return Ok(SyncEvent::Applied {
                            namespace,
                            revision,
                            paths,
                        });
                    }
                    ApplyResult::Duplicate => continue,
                    ApplyResult::InstanceChanged | ApplyResult::Gap { .. } => {
                        return self.resync_or_unavailable().await;
                    }
                },
                SyncInput::OwnerChanged { new_owner } if new_owner.is_empty() => {
                    return Ok(SyncEvent::ServiceUnavailable);
                }
                SyncInput::OwnerChanged { .. } => {
                    return self.resync_or_unavailable().await;
                }
                SyncInput::Malformed(_) | SyncInput::BufferOverflow | SyncInput::Ignored => {
                    return self.resync_or_unavailable().await;
                }
                SyncInput::StreamEnded => {
                    self.live = None;
                    self.reconnect().await?;
                    return Ok(self.reconnected_event());
                }
            }
        }
    }

    /// Replaces the cached state with a fresh snapshot and drains queued events.
    ///
    /// Match rules remain installed across this operation. A failed attempt is
    /// retried with a new snapshot up to [`MAX_SYNC_RESYNC_ATTEMPTS`].
    pub async fn resync(&mut self) -> Result<SyncEvent, ClientError> {
        self.refresh().await?;
        Ok(self.resynchronized_event())
    }

    /// Re-establishes a bus connection, reinstalls match rules and resynchronizes.
    pub async fn reconnect(&mut self) -> Result<SyncEvent, ClientError> {
        self.reconnect_budget.reset();
        let mut last_error = None;
        while self.reconnect_budget.take() {
            let connection = match self.bus_address.as_deref() {
                Some(address) => SessionClient::connect_to(address).await,
                None => SessionClient::connect().await,
            };
            match connection {
                Ok(client) => match live_stream(&client, &self.namespaces).await {
                    Ok(live) => {
                        self.client = client;
                        self.live = Some(live);
                        self.resync_budget.reset();
                        return self.resync().await;
                    }
                    Err(error) => last_error = Some(error),
                },
                Err(error) => last_error = Some(error),
            }
        }
        let message = last_error
            .map(|error| error.message().to_string())
            .unwrap_or_else(|| "no reconnection attempt was made".to_string());
        Err(ClientError::new("SYNC_RECONNECT_FAILED", message))
    }

    async fn refresh(&mut self) -> Result<(), ClientError> {
        self.resync_budget.reset();
        loop {
            let Some(stream) = self.live.as_mut() else {
                return Err(ClientError::new(
                    "SYNC_RECONNECT_FAILED",
                    "no signal stream is installed",
                ));
            };
            let buffered = drain_ready(stream);
            let snapshot = self.client.snapshot(&self.namespaces).await?;
            let mut state = SyncState::from_snapshot(snapshot)?;
            let mut retry = false;
            for input in buffered {
                match input {
                    SyncInput::Config(change) => match state.apply(&change) {
                        Ok(ApplyResult::Applied { .. } | ApplyResult::Duplicate) => {}
                        Ok(ApplyResult::InstanceChanged | ApplyResult::Gap { .. }) | Err(_) => {
                            retry = true;
                            break;
                        }
                    },
                    SyncInput::Malformed(_)
                    | SyncInput::OwnerChanged { .. }
                    | SyncInput::Ignored
                    | SyncInput::BufferOverflow
                    | SyncInput::StreamEnded => {
                        retry = true;
                        break;
                    }
                }
            }
            if !retry {
                self.state = state;
                return Ok(());
            }
            if !self.resync_budget.take() {
                return Err(ClientError::new(
                    "SYNC_RESYNC_FAILED",
                    "events could not be reconciled with a fresh snapshot",
                ));
            }
        }
    }

    async fn resync_or_unavailable(&mut self) -> Result<SyncEvent, ClientError> {
        match self.resync().await {
            Ok(event) => Ok(event),
            Err(error) if error.code() == "SERVICE_UNAVAILABLE" => {
                Ok(SyncEvent::ServiceUnavailable)
            }
            Err(error) => Err(error),
        }
    }

    fn resynchronized_event(&self) -> SyncEvent {
        SyncEvent::Resynchronized {
            instance_id: self.state.instance_id().to_string(),
            revision: self.state.revision(),
        }
    }

    fn reconnected_event(&self) -> SyncEvent {
        SyncEvent::Reconnected {
            instance_id: self.state.instance_id().to_string(),
            revision: self.state.revision(),
        }
    }
}

/// Decodes a snapshot's wire map for callers that need raw variants.
pub fn snapshot_data(snapshot: &Snapshot) -> &WireMap {
    &snapshot.data
}

#[cfg(test)]
mod tests {
    use std::num::NonZeroUsize;

    use zbus::{OwnedVariant, Variant};

    use super::*;
    use crate::dbus::{owned_variant_from_value, schema_to_wire};

    fn variant(value: Value) -> OwnedVariant {
        owned_variant_from_value(&value).expect("variant encodes")
    }

    fn change(
        namespace: &str,
        instance: &str,
        from: u64,
        to: u64,
        fields: impl IntoIterator<Item = (&'static str, Value)>,
    ) -> ConfigChange {
        ConfigChange {
            namespace: namespace.to_string(),
            instance_id: instance.to_string(),
            from_revision: from,
            to_revision: to,
            origin: "set".to_string(),
            changes: fields
                .into_iter()
                .map(|(key, value)| (key.to_string(), variant(value)))
                .collect(),
            removed: Vec::new(),
        }
    }

    fn state() -> SyncState {
        SyncState {
            instance_id: "instance-1".to_string(),
            revision: 10,
            namespace_revisions: BTreeMap::from([
                ("config.panel".to_string(), 10),
                ("config.osd".to_string(), 8),
            ]),
            data: BTreeMap::from([("config.panel.height".to_string(), Value::Integer(32))]),
        }
    }

    #[test]
    fn snapshot_decodes_values_and_revisions() {
        let snapshot = Snapshot {
            instance_id: "instance-1".to_string(),
            revision: 9,
            namespace_revisions: BTreeMap::from([("config.panel".to_string(), 9)]),
            data: BTreeMap::from([(
                "config.panel.height".to_string(),
                variant(Value::Integer(48)),
            )]),
        };
        let map_len = snapshot_data(&snapshot).len();
        let state = SyncState::from_snapshot(snapshot).expect("snapshot decodes");
        assert_eq!(state.instance_id(), "instance-1");
        assert_eq!(state.revision(), 9);
        assert_eq!(state.namespace_revision("config.panel"), Some(9));
        assert_eq!(state.namespace_revision("meta"), None);
        assert_eq!(state.get("config.panel.height"), Some(&Value::Integer(48)));
        assert_eq!(state.get("config.panel.missing"), None);
        assert_eq!(map_len, 1);
    }

    #[test]
    fn from_snapshot_rejects_an_undecodable_variant() {
        let bad = OwnedVariant::try_from(Variant::U64(u64::MAX)).expect("variant");
        let snapshot = Snapshot {
            instance_id: "instance-1".to_string(),
            revision: 1,
            namespace_revisions: BTreeMap::new(),
            data: BTreeMap::from([("config.panel.height".to_string(), bad)]),
        };
        assert!(SyncState::from_snapshot(snapshot).is_err());
    }

    #[test]
    fn valid_event_advances_only_its_namespace() {
        let mut state = state();
        let event = change(
            "config.panel",
            "instance-1",
            10,
            11,
            [("config.panel.height", Value::Integer(48))],
        );
        assert_eq!(
            state.apply(&event).expect("event applies"),
            ApplyResult::Applied {
                namespace: "config.panel".to_string(),
                revision: 11,
                paths: vec!["config.panel.height".to_string()],
            }
        );
        assert_eq!(state.revision(), 11);
        assert_eq!(state.namespace_revision("config.panel"), Some(11));
        assert_eq!(state.namespace_revision("config.osd"), Some(8));
        assert_eq!(state.get("config.panel.height"), Some(&Value::Integer(48)));
    }

    #[test]
    fn first_event_for_a_new_namespace_starts_at_zero() {
        let mut state = state();
        let event = change(
            "config.missing",
            "instance-1",
            0,
            11,
            [("config.missing.value", Value::Bool(true))],
        );
        assert!(matches!(
            state.apply(&event).expect("event applies"),
            ApplyResult::Applied { .. }
        ));
        assert_eq!(state.namespace_revision("config.missing"), Some(11));
    }

    #[test]
    fn duplicate_events_do_not_change_state() {
        let mut state = state();
        let event = change(
            "config.panel",
            "instance-1",
            9,
            10,
            [("config.panel.height", Value::Integer(99))],
        );
        assert_eq!(
            state.apply(&event).expect("duplicate is ignored"),
            ApplyResult::Duplicate
        );
        assert_eq!(state.get("config.panel.height"), Some(&Value::Integer(32)));
        assert_eq!(state.revision(), 10);
    }

    #[test]
    fn instance_change_is_reported_without_mutating_state() {
        let mut state = state();
        let event = change("config.panel", "instance-2", 10, 11, []);
        assert_eq!(
            state.apply(&event).expect("instance change is detected"),
            ApplyResult::InstanceChanged
        );
        assert_eq!(state.revision(), 10);
        assert_eq!(state.namespace_revision("config.panel"), Some(10));
    }

    #[test]
    fn revision_gap_is_reported_without_mutating_state() {
        let mut state = state();
        let event = change(
            "config.panel",
            "instance-1",
            9,
            12,
            [("config.panel.height", Value::Integer(99))],
        );
        assert_eq!(
            state.apply(&event).expect("gap is detected"),
            ApplyResult::Gap {
                namespace: "config.panel".to_string(),
                expected: 10,
                found: 9,
            }
        );
        assert_eq!(state.get("config.panel.height"), Some(&Value::Integer(32)));
    }

    #[test]
    fn unrelated_namespace_event_does_not_invalidate_other_chains() {
        let mut state = state();
        let event = change(
            "config.osd",
            "instance-1",
            8,
            11,
            [("config.osd.duration", Value::Integer(200))],
        );
        assert_eq!(
            state.apply(&event).expect("event applies"),
            ApplyResult::Applied {
                namespace: "config.osd".to_string(),
                revision: 11,
                paths: vec!["config.osd.duration".to_string()],
            }
        );
        assert_eq!(state.namespace_revision("config.panel"), Some(10));
    }

    #[test]
    fn removed_paths_are_deleted_and_reported() {
        let mut state = state();
        let mut event = change("config.panel", "instance-1", 10, 11, []);
        event.removed.push("config.panel.height".to_string());
        assert_eq!(
            state.apply(&event).expect("removal applies"),
            ApplyResult::Applied {
                namespace: "config.panel".to_string(),
                revision: 11,
                paths: vec!["config.panel.height".to_string()],
            }
        );
        assert_eq!(state.get("config.panel.height"), None);
    }

    #[test]
    fn event_with_a_path_outside_its_namespace_is_rejected() {
        let mut state = state();
        let event = change(
            "config.panel",
            "instance-1",
            10,
            11,
            [("osd.duration", Value::Integer(1))],
        );
        let error = state.apply(&event).expect_err("path is rejected");
        assert_eq!(error.code(), ErrorCode::InvalidValue.as_str());
        assert_eq!(state.revision(), 10);
    }

    #[test]
    fn malformed_path_is_rejected() {
        let mut state = state();
        let event = change("config.panel", "instance-1", 10, 11, []);
        let mut invalid = event.clone();
        invalid
            .changes
            .insert("bad..path".to_string(), variant(Value::Integer(1)));
        assert!(state.apply(&invalid).is_err());
    }

    #[test]
    fn malformed_variant_is_rejected_without_mutating_state() {
        let mut state = state();
        let event = change("config.panel", "instance-1", 10, 11, []);
        let mut invalid = event.clone();
        invalid.changes.insert(
            "config.panel.height".to_string(),
            OwnedVariant::try_from(Variant::U64(u64::MAX)).expect("u64 variant"),
        );
        assert!(state.apply(&invalid).is_err());
        assert_eq!(state.get("config.panel.height"), Some(&Value::Integer(32)));
    }

    #[test]
    fn buffer_boundaries_are_enforced() {
        let mut buffer = EventBuffer::new(2);
        assert!(buffer.is_empty());
        let first = change("config.panel", "instance-1", 10, 11, []);
        let second = first.clone();
        let third = first.clone();
        assert!(buffer.push(first));
        assert_eq!(buffer.len(), 1);
        assert!(buffer.push(second));
        assert_eq!(buffer.len(), 2);
        assert!(!buffer.push(third));
        assert!(buffer.overflowed());
        assert_eq!(buffer.drain().len(), 2);
        assert!(!buffer.overflowed());
        assert!(buffer.is_empty());
    }

    #[test]
    fn retry_budget_boundaries_are_enforced() {
        let mut budget = RetryBudget::new(2);
        assert_eq!(budget.limit(), 2);
        assert!(budget.take());
        assert!(!budget.exhausted());
        assert!(budget.take());
        assert!(budget.exhausted());
        assert!(!budget.take());
        budget.reset();
        assert!(budget.take());
    }

    #[test]
    fn namespace_validation_accepts_empty_and_rejects_invalid() {
        assert!(validate_namespaces(&[]).is_ok());
        assert!(validate_namespaces(&["config.panel".to_string()]).is_ok());
        assert!(validate_namespaces(&["bad..name".to_string()]).is_err());
    }

    #[test]
    fn decoder_distinguishes_config_owner_and_ignored_signals() {
        let config_message = zbus::Message::signal(
            "/org/theos/Session1/Manager",
            "org.theos.Session1.Config",
            "ConfigChanged",
        )
        .build(&(
            "config.panel".to_string(),
            "instance-1".to_string(),
            1_u64,
            2_u64,
            "set".to_string(),
            WireMap::new(),
            Vec::<String>::new(),
        ))
        .expect("message builds");
        assert!(matches!(
            decode_config(config_message),
            SyncInput::Config(_)
        ));
        let owner_message =
            zbus::Message::signal(DBUS_OBJECT_PATH, DBUS_INTERFACE, NAME_OWNER_CHANGED)
                .build(&(
                    SERVICE_NAME.to_string(),
                    "old".to_string(),
                    "new".to_string(),
                ))
                .expect("message builds");
        assert_eq!(
            decode_owner(owner_message),
            SyncInput::OwnerChanged {
                new_owner: "new".to_string()
            }
        );
        let other_message =
            zbus::Message::signal(DBUS_OBJECT_PATH, DBUS_INTERFACE, NAME_OWNER_CHANGED)
                .build(&(
                    "org.other.Service".to_string(),
                    "old".to_string(),
                    "new".to_string(),
                ))
                .expect("message builds");
        assert_eq!(decode_owner(other_message), SyncInput::Ignored);
    }

    #[test]
    fn queue_size_is_a_usable_bound() {
        assert_eq!(
            SYNC_MATCH_QUEUE_SIZE,
            NonZeroUsize::new(16).expect("nonzero")
        );
    }

    #[test]
    fn schema_wire_map_can_be_used_as_change_payload() {
        let schema = schema_to_wire(&crate::schema::Schema {
            schema_version: 1,
            namespace: Namespace::parse("config.panel").expect("namespace"),
            owner: crate::registry::ProgramId::parse("org.theos.panel").expect("program"),
            custom: true,
            keys: BTreeMap::new(),
            renames: BTreeMap::new(),
        })
        .expect("schema converts");
        assert!(schema.contains_key("namespace"));
    }
}
