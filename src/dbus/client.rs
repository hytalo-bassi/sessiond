//! Public client facade for the D-Bus service.
//!
//! The CLI and embedding applications use this module instead of constructing
//! raw method calls. It contains no configuration rules: values, errors and
//! revisions all come from the service, so clients cannot drift from the
//! daemon's authority.

use std::collections::BTreeMap;

use zbus::connection::Builder as ConnectionBuilder;
use zbus::message::{Message, Type};
use zbus::{Connection, MatchRule, MessageStream, OwnedVariant, Variant};

use super::{
    CONFIG_INTERFACE, ERROR_PREFIX, MANAGER_INTERFACE, OBJECT_PATH, SERVICE_NAME, WireMap,
    owned_variant_from_value, value_from_variant,
};
use crate::error::ConfigError;
use crate::limits::SYNC_MATCH_QUEUE_SIZE;
use crate::value::Value;

/// A failure reported by the service or by the local bus connection.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ClientError {
    code: String,
    message: String,
}

impl ClientError {
    /// Creates a client error with an explicit stable code.
    pub fn new(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            code: code.into(),
            message: message.into(),
        }
    }

    /// Returns the stable error code.
    pub fn code(&self) -> &str {
        &self.code
    }

    /// Returns the human-readable error message.
    pub fn message(&self) -> &str {
        &self.message
    }
}

impl std::fmt::Display for ClientError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "{}: {}", self.code, self.message)
    }
}

impl std::error::Error for ClientError {}

impl From<ConfigError> for ClientError {
    fn from(error: ConfigError) -> Self {
        Self::new(error.code.as_str(), error.message)
    }
}

impl From<zbus::Error> for ClientError {
    fn from(error: zbus::Error) -> Self {
        match error {
            zbus::Error::MethodError(name, message, _) => {
                let name = name.as_str();
                let code = name
                    .strip_prefix(ERROR_PREFIX)
                    .and_then(|rest| rest.strip_prefix('.'))
                    .unwrap_or("DBUS_ERROR");
                Self::new(
                    code,
                    message.unwrap_or_else(|| format!("service returned {name}")),
                )
            }
            other => Self::new("SERVICE_UNAVAILABLE", other.to_string()),
        }
    }
}

/// Effective snapshot returned by `GetSnapshot`.
#[derive(Clone, Debug, PartialEq)]
pub struct Snapshot {
    /// Identifies the daemon lifetime.
    pub instance_id: String,
    /// Global revision of the effective configuration.
    pub revision: u64,
    /// Last-changed revision of each served namespace.
    pub namespace_revisions: BTreeMap<String, u64>,
    /// Effective values keyed by full configuration path.
    pub data: WireMap,
}

/// One value returned by `Get`, with the revision that produced it.
#[derive(Clone, Debug, PartialEq)]
pub struct KeyRead {
    /// Revision that produced the value.
    pub revision: u64,
    /// Effective value decoded from the D-Bus variant.
    pub value: Value,
}

/// Applied and durable state reported by a mutation reply.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MutationOutcome {
    /// Revision created by the mutation.
    pub revision: u64,
    /// Whether persistence confirmed this revision before the reply.
    pub durable: bool,
}

/// One decoded `ConfigChanged` signal.
#[derive(Clone, Debug, PartialEq)]
pub struct ConfigChange {
    /// Namespace of the change; also the signal's `arg0`.
    pub namespace: String,
    /// Identifies the daemon lifetime that emitted the event.
    pub instance_id: String,
    /// Revision before the change.
    pub from_revision: u64,
    /// Revision after the change.
    pub to_revision: u64,
    /// Emitter label; clients must ignore unknown origins.
    pub origin: String,
    /// Changed values keyed by full configuration path.
    pub changes: WireMap,
    /// Paths whose overrides were removed.
    pub removed: Vec<String>,
}

impl ConfigChange {
    /// Decodes a `ConfigChanged` signal body.
    ///
    /// Returns `SERVICE_UNAVAILABLE` if the message is malformed, so a bad
    /// event never terminates a watcher silently.
    pub fn from_message(message: &Message) -> Result<Self, ClientError> {
        let (namespace, instance_id, from_revision, to_revision, origin, changes, removed) =
            message
                .body()
                .deserialize::<(String, String, u64, u64, String, WireMap, Vec<String>)>()
                .map_err(|error| ClientError::new("SERVICE_UNAVAILABLE", error.to_string()))?;
        Ok(Self {
            namespace,
            instance_id,
            from_revision,
            to_revision,
            origin,
            changes,
            removed,
        })
    }
}

/// Builds the `a{sv}` options accepted by mutation methods.
pub fn mutation_options(
    expected_revision: Option<u64>,
    wait_durable: bool,
) -> Result<WireMap, ClientError> {
    let mut options = WireMap::new();
    if let Some(revision) = expected_revision {
        options.insert(
            "expected_revision".to_string(),
            OwnedVariant::try_from(Variant::U64(revision))
                .map_err(|error| ClientError::new("INVALID_VALUE", error.to_string()))?,
        );
    }
    if wait_durable {
        options.insert(
            "wait_durable".to_string(),
            OwnedVariant::try_from(Variant::Bool(true))
                .map_err(|error| ClientError::new("INVALID_VALUE", error.to_string()))?,
        );
    }
    Ok(options)
}

/// Async wrapper around the public D-Bus service API.
#[derive(Clone, Debug)]
pub struct SessionClient {
    connection: Connection,
}

impl SessionClient {
    /// Connects to the session bus.
    ///
    /// The bus address is taken from `DBUS_SESSION_BUS_ADDRESS`, so tests can
    /// point the client at a private bus without changing its behavior.
    pub async fn connect() -> Result<Self, ClientError> {
        Ok(Self::from_connection(Connection::session().await?))
    }

    /// Connects to an explicit bus address for private-bus clients.
    pub async fn connect_to(address: &str) -> Result<Self, ClientError> {
        let connection = ConnectionBuilder::address(address).build().await?;
        Ok(Self::from_connection(connection))
    }

    /// Wraps an existing connection.
    pub fn from_connection(connection: Connection) -> Self {
        Self { connection }
    }

    /// Returns the wrapped connection.
    pub fn connection(&self) -> &Connection {
        &self.connection
    }

    /// Returns an effective snapshot for the selected namespaces.
    ///
    /// An empty list means all served namespaces.
    pub async fn snapshot(&self, namespaces: &[String]) -> Result<Snapshot, ClientError> {
        let (instance_id, revision, namespace_revisions, data) = self
            .call::<(String, u64, BTreeMap<String, u64>, WireMap), _>(
                MANAGER_INTERFACE,
                "GetSnapshot",
                &(namespaces.to_vec(),),
            )
            .await?;
        Ok(Snapshot {
            instance_id,
            revision,
            namespace_revisions,
            data,
        })
    }

    /// Returns one value and the revision that produced it.
    pub async fn get(&self, path: &str) -> Result<KeyRead, ClientError> {
        let (revision, variant): (u64, OwnedVariant) = self
            .call(MANAGER_INTERFACE, "Get", &(path.to_string(),))
            .await?;
        Ok(KeyRead {
            revision,
            value: value_from_variant(&variant)?,
        })
    }

    /// Returns the active schema of one namespace in its wire form.
    pub async fn get_schema(&self, namespace: &str) -> Result<WireMap, ClientError> {
        self.call(MANAGER_INTERFACE, "GetSchema", &(namespace.to_string(),))
            .await
    }

    /// Returns the default, user and override layers for one path.
    pub async fn get_layers(&self, path: &str) -> Result<WireMap, ClientError> {
        self.call(MANAGER_INTERFACE, "GetLayers", &(path.to_string(),))
            .await
    }

    /// Applies one mutation and reports whether it is already durable.
    pub async fn set(
        &self,
        path: &str,
        value: &Value,
        options: &WireMap,
    ) -> Result<MutationOutcome, ClientError> {
        let (revision, durable) = self
            .call::<(u64, bool), _>(
                CONFIG_INTERFACE,
                "Set",
                &(
                    path.to_string(),
                    owned_variant_from_value(value)?,
                    options.clone(),
                ),
            )
            .await?;
        Ok(MutationOutcome { revision, durable })
    }

    /// Removes the override for one path.
    pub async fn reset(
        &self,
        path: &str,
        options: &WireMap,
    ) -> Result<MutationOutcome, ClientError> {
        let (revision, durable) = self
            .call::<(u64, bool), _>(
                CONFIG_INTERFACE,
                "Reset",
                &(path.to_string(), options.clone()),
            )
            .await?;
        Ok(MutationOutcome { revision, durable })
    }

    /// Rereads the user file and shipped schemas in one transaction.
    pub async fn reload(&self) -> Result<(), ClientError> {
        self.call::<(), _>(CONFIG_INTERFACE, "Reload", &()).await
    }

    /// Requests immediate persistence and returns the durable revision.
    pub async fn flush(&self) -> Result<u64, ClientError> {
        self.call::<u64, _>(CONFIG_INTERFACE, "Flush", &()).await
    }

    /// Subscribes to `ConfigChanged` with an optional exact `arg0` filter.
    ///
    /// This is a bus match rule, not a daemon-side subscription: no polling or
    /// retained event history is introduced.
    pub async fn watch_config_changed(
        &self,
        namespace: Option<&str>,
    ) -> Result<MessageStream, ClientError> {
        let mut builder = MatchRule::builder()
            .msg_type(Type::Signal)
            .sender(SERVICE_NAME)
            .path(OBJECT_PATH)
            .interface(CONFIG_INTERFACE)
            .member("ConfigChanged");
        if let Some(namespace) = namespace {
            builder = builder.arg(0, namespace.to_string());
        }
        let rule = builder.build()?;
        Ok(
            MessageStream::for_match_rule(rule, &self.connection, Some(SYNC_MATCH_QUEUE_SIZE))
                .await?,
        )
    }

    async fn call<T, B>(&self, interface: &str, method: &str, body: &B) -> Result<T, ClientError>
    where
        T: serde::de::DeserializeOwned + zbus::DynamicType + zbus::wire::Type,
        B: serde::Serialize + zbus::DynamicType,
    {
        let message = self
            .connection
            .call_method(
                Some(SERVICE_NAME),
                OBJECT_PATH,
                Some(interface),
                method,
                body,
            )
            .await?;
        Ok(message.body().deserialize::<T>()?)
    }
}
