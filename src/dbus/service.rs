//! D-Bus service implementation.
//!
//! The object-server handlers in this module are deliberately thin: they
//! decode native D-Bus arguments, send a command to one worker thread, and
//! translate the reply back into D-Bus values. The worker owns the
//! [`ConfigStore`] and performs all filesystem work away from the IPC event
//! loop. Signals are emitted by the worker on the same connection so they are
//! never delayed by a pending write.

// zbus generates emitters whose arity is fixed by the D-Bus signal signatures.
#![allow(clippy::too_many_arguments)]

use std::collections::{BTreeMap, BTreeSet};
use std::num::NonZeroUsize;
use std::sync::{Mutex, mpsc};
use std::thread::{self, JoinHandle};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use futures_channel::oneshot;
use futures_util::StreamExt;
use futures_util::future::{Either, select};
use zbus::fdo;
use zbus::message::{Header, Type};
use zbus::names::BusName;
use zbus::object_server::SignalEmitter;
use zbus::{Connection, MatchRule, MessageStream};

use super::{
    CONFIG_INTERFACE, OBJECT_PATH, SERVICE_NAME, SessionError, WireMap, config_map_to_wire,
    ensure_namespace_filter_bound, ensure_request_bound, ensure_snapshot_bound,
    ensure_wire_map_bound, mutation_options_from_wire, owned_variant_from_value, schema_from_wire,
    schema_to_wire, value_from_variant,
};
use crate::engine::{ChangeOrigin, ConfigChangedEvent, Engine, MutationOptions, MutationResult};
use crate::error::{ConfigError, ErrorCode};
use crate::layer::{ConfigMap, LayerValues};
use crate::path::{ConfigPath, Namespace};
use crate::persistence::{ConfigStore, PersistedEvent, StorePaths};
use crate::registry::{NamespaceStatus, ProgramId, SchemaOrigin};
use crate::schema::Schema;
use crate::value::Value;
use crate::watch::{ConfigWatchEvent, ConfigWatcher};

/// Upper bound on commands waiting for the single store worker.
///
/// A bounded queue prevents a slow filesystem from allowing unbounded client
/// requests to accumulate in memory. Excess callers receive `RATE_LIMITED`.
const MAX_PENDING_COMMANDS: usize = 128;
/// Upper bound on queued bus `NameOwnerChanged` messages for the presence watcher.
const MAX_PRESENCE_EVENTS: usize = 64;
/// Protocol version reported by `meta.protocol_version`.
const PROTOCOL_VERSION: &str = "1";

type Reply<T> = oneshot::Sender<Result<T, ConfigError>>;

#[derive(Debug)]
struct SnapshotData {
    instance_id: String,
    revision: u64,
    namespace_revisions: BTreeMap<String, u64>,
    data: WireMap,
}

enum Command {
    Snapshot {
        namespaces: Vec<String>,
        reply: Reply<SnapshotData>,
    },
    Get {
        path: ConfigPath,
        reply: Reply<(u64, Value)>,
    },
    GetSchema {
        namespace: Namespace,
        reply: Reply<WireMap>,
    },
    GetLayers {
        path: ConfigPath,
        reply: Reply<WireMap>,
    },
    Set {
        path: ConfigPath,
        value: Value,
        options: MutationOptions,
        reply: Reply<(u64, bool)>,
    },
    SetMany {
        values: BTreeMap<ConfigPath, Value>,
        options: MutationOptions,
        reply: Reply<(u64, bool)>,
    },
    Reset {
        path: ConfigPath,
        options: MutationOptions,
        reply: Reply<(u64, bool)>,
    },
    Reload {
        reply: Reply<()>,
    },
    HotReload,
    WatcherFailed,
    WatcherRecovered,
    Flush {
        reply: Reply<u64>,
    },
    Register {
        program_id: ProgramId,
        schema: Schema,
        live: bool,
        reply: Reply<u64>,
    },
    Unregister {
        namespace: Namespace,
        sender: Option<String>,
        reply: Reply<()>,
    },
    Presence {
        program_id: ProgramId,
        live: bool,
    },
    Shutdown,
}

#[derive(Clone)]
struct Client {
    sender: mpsc::SyncSender<Command>,
}

impl Client {
    async fn request<T>(&self, build: impl FnOnce(Reply<T>) -> Command) -> Result<T, SessionError> {
        let (sender, receiver) = oneshot::channel();
        self.sender.try_send(build(sender)).map_err(|_| {
            SessionError::RateLimited(format!(
                "more than {MAX_PENDING_COMMANDS} requests are pending"
            ))
        })?;
        Ok(receiver.await.map_err(|_| {
            SessionError::RateLimited("the configuration worker stopped".to_string())
        })??)
    }
}

/// Threads and senders owned during [`SessionDaemon::start`].
///
/// Startup has several fallible stages after the first helper thread exists.
/// This guard stops those helpers on every error path before the service name
/// is acquired, so a failed start leaves no orphaned worker or watcher.
struct StartupGuard {
    stop: Option<mpsc::Sender<()>>,
    watcher_stop: Option<oneshot::Sender<()>>,
    worker: mpsc::SyncSender<Command>,
    watcher_thread: Option<JoinHandle<()>>,
    worker_thread: Option<JoinHandle<()>>,
    config_watcher: Option<ConfigWatcher>,
}

impl StartupGuard {
    fn new(
        stop: mpsc::Sender<()>,
        worker: mpsc::SyncSender<Command>,
        watcher_stop: oneshot::Sender<()>,
    ) -> Self {
        Self {
            stop: Some(stop),
            watcher_stop: Some(watcher_stop),
            worker,
            watcher_thread: None,
            worker_thread: None,
            config_watcher: None,
        }
    }

    /// Transfers ownership to a successfully started daemon.
    fn disarm(mut self) -> StartedParts {
        StartedParts {
            stop: self.stop.take(),
            watcher_stop: self.watcher_stop.take(),
            worker_thread: self.worker_thread.take(),
            watcher_thread: self.watcher_thread.take(),
            config_watcher: self.config_watcher.take(),
        }
    }

    fn stop_running_parts(&mut self) {
        if self.watcher_thread.is_none()
            && self.worker_thread.is_none()
            && self.config_watcher.is_none()
        {
            return;
        }
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(());
        }
        if let Some(mut watcher) = self.config_watcher.take() {
            watcher.shutdown();
        }
        if let Some(stop) = self.watcher_stop.take() {
            let _ = stop.send(());
        }
        let _ = self.worker.send(Command::Shutdown);
        if let Some(thread) = self.watcher_thread.take() {
            let _ = thread.join();
        }
        if let Some(thread) = self.worker_thread.take() {
            let _ = thread.join();
        }
    }
}

impl Drop for StartupGuard {
    fn drop(&mut self) {
        self.stop_running_parts();
    }
}

struct StartedParts {
    stop: Option<mpsc::Sender<()>>,
    watcher_stop: Option<oneshot::Sender<()>>,
    worker_thread: Option<JoinHandle<()>>,
    watcher_thread: Option<JoinHandle<()>>,
    config_watcher: Option<ConfigWatcher>,
}

/// Running D-Bus service handle.
///
/// The service name is requested only after the store is loaded, the worker is
/// running and all interfaces are registered. Dropping the handle does not
/// terminate the worker; call [`SessionDaemon::shutdown`] for orderly cleanup.
pub struct SessionDaemon {
    connection: Connection,
    worker: mpsc::SyncSender<Command>,
    stop: Mutex<Option<mpsc::Sender<()>>>,
    stop_receiver: Mutex<Option<mpsc::Receiver<()>>>,
    watcher_stop: Mutex<Option<oneshot::Sender<()>>>,
    worker_thread: Mutex<Option<JoinHandle<()>>>,
    watcher_thread: Mutex<Option<JoinHandle<()>>>,
    config_watcher: Mutex<Option<ConfigWatcher>>,
}

impl SessionDaemon {
    /// Loads the store, starts its worker and registers the service on `connection`.
    pub fn start(connection: Connection, paths: StorePaths) -> Result<Self, zbus::Error> {
        let config_file = paths.user_config();
        let (mut store, _) = ConfigStore::open(paths).map_err(|error| {
            zbus::Error::Failure(format!(
                "cannot open configuration store: {}",
                error.code.as_str()
            ))
        })?;
        let program_owners = store
            .engine()
            .namespace_info()
            .into_iter()
            .map(|info| info.owner)
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect::<Vec<_>>();
        let emitter = SignalEmitter::new(&connection, OBJECT_PATH)?.into_owned();
        let (command_sender, command_receiver) = mpsc::sync_channel(MAX_PENDING_COMMANDS);
        let (stop, stop_receiver) = mpsc::channel();
        let (watcher_stop, watcher_stop_receiver) = oneshot::channel();
        let (presence_ready, presence_ready_rx) = oneshot::channel();
        let mut cleanup = StartupGuard::new(stop, command_sender.clone(), watcher_stop);
        let watcher_thread = spawn_presence_watcher(
            connection.clone(),
            command_sender.clone(),
            watcher_stop_receiver,
            presence_ready,
        )?;
        cleanup.watcher_thread = Some(watcher_thread);

        // Wait until the match rule is installed, then query current owners
        // once. Applying presence before the worker accepts requests means a
        // client that can resolve the service name never observes startup
        // status that has not been reconciled. A change during this window is
        // still delivered by the queued NameOwnerChanged signal.
        zbus::block_on(async {
            presence_ready_rx.await.map_err(|_| {
                zbus::Error::Failure("presence watcher stopped during startup".to_string())
            })?;
            if !program_owners.is_empty() {
                let proxy = fdo::DBusProxy::new(&connection).await?;
                let names = proxy.list_names().await?;
                for owner in &program_owners {
                    let live = names.iter().any(|name| name.as_str() == owner.as_str());
                    store.set_program_presence(owner, live);
                }
            }
            Ok::<(), zbus::Error>(())
        })?;

        let worker_connection = connection.clone();
        let worker_thread = thread::Builder::new()
            .name("theos-sessiond-store".to_string())
            .spawn(move || {
                Worker::new(store, worker_connection, emitter, command_receiver).run();
            })
            .map_err(|error| zbus::Error::Failure(error.to_string()))?;
        cleanup.worker_thread = Some(worker_thread);

        // The watcher is established before the service name is acquired so
        // edits during startup are still delivered to the worker. Notification
        // delivery uses the bounded command queue, never an unbounded buffer.
        let watch_commands = command_sender.clone();
        let config_watcher = ConfigWatcher::start(config_file, move |event| {
            let command = match event {
                ConfigWatchEvent::Reload => Command::HotReload,
                ConfigWatchEvent::Failed => Command::WatcherFailed,
                ConfigWatchEvent::Recovered => Command::WatcherRecovered,
            };
            if watch_commands.send(command).is_err() {
                eprintln!("theos-sessiond: config watcher command queue is closed");
            }
        })
        .map_err(|error| zbus::Error::Failure(error.to_string()))?;
        cleanup.config_watcher = Some(config_watcher);

        let parts = cleanup.disarm();
        let daemon = Self {
            connection,
            worker: command_sender.clone(),
            stop: Mutex::new(parts.stop),
            stop_receiver: Mutex::new(Some(stop_receiver)),
            watcher_stop: Mutex::new(parts.watcher_stop),
            worker_thread: Mutex::new(parts.worker_thread),
            watcher_thread: Mutex::new(parts.watcher_thread),
            config_watcher: Mutex::new(parts.config_watcher),
        };

        let client = Client {
            sender: command_sender,
        };
        let startup = zbus::block_on(async {
            let object_server = daemon.connection.object_server();
            object_server
                .at(OBJECT_PATH, ManagerInterface::new(client.clone()))
                .await?;
            object_server
                .at(OBJECT_PATH, ConfigInterface::new(client.clone()))
                .await?;
            object_server
                .at(OBJECT_PATH, RegistryInterface::new(client.clone()))
                .await?;
            // Request without ALLOW_REPLACEMENT or REPLACE_EXISTING. A second
            // daemon must fail instead of stealing the name from a healthy
            // owner, and DO_NOT_QUEUE prevents a hidden queue entry that would
            // make a failed start look ready.
            daemon
                .connection
                .request_name_with_flags(SERVICE_NAME, fdo::RequestNameFlags::DO_NOT_QUEUE)
                .await?;
            Ok(())
        });
        if let Err(error) = startup {
            daemon.shutdown();
            return Err(error);
        }
        Ok(daemon)
    }

    /// Returns the connection used by the service.
    pub fn connection(&self) -> &Connection {
        &self.connection
    }

    /// Blocks until [`SessionDaemon::shutdown`] is called.
    pub fn run(&self) {
        let receiver = self
            .stop_receiver
            .lock()
            .ok()
            .and_then(|mut guard| guard.take());
        match receiver {
            Some(receiver) => {
                let _ = receiver.recv();
                self.shutdown();
            }
            None => self.shutdown(),
        }
    }

    /// Stops the presence watcher and gives the store worker one final flush.
    pub fn shutdown(&self) {
        if let Some(stop) = self.stop.lock().ok().and_then(|mut guard| guard.take()) {
            let _ = stop.send(());
        }
        if let Some(mut watcher) = self
            .config_watcher
            .lock()
            .ok()
            .and_then(|mut guard| guard.take())
        {
            watcher.shutdown();
        }
        if let Some(stop) = self
            .watcher_stop
            .lock()
            .ok()
            .and_then(|mut guard| guard.take())
        {
            let _ = stop.send(());
        }
        let _ = self.worker.send(Command::Shutdown);
        if let Some(thread) = self
            .watcher_thread
            .lock()
            .ok()
            .and_then(|mut guard| guard.take())
        {
            let _ = thread.join();
        }
        if let Some(thread) = self
            .worker_thread
            .lock()
            .ok()
            .and_then(|mut guard| guard.take())
        {
            let _ = thread.join();
        }
    }
}

/// Serves the session daemon on an already-created connection.
pub fn serve_on(connection: Connection, paths: StorePaths) -> Result<(), zbus::Error> {
    let daemon = SessionDaemon::start(connection, paths)?;
    daemon.run();
    Ok(())
}

/// Connects to the session bus and serves until shutdown.
pub fn serve(paths: StorePaths) -> Result<(), zbus::Error> {
    let connection = zbus::block_on(Connection::session())?;
    serve_on(connection, paths)
}

fn spawn_presence_watcher(
    connection: Connection,
    sender: mpsc::SyncSender<Command>,
    mut stop: oneshot::Receiver<()>,
    ready: oneshot::Sender<()>,
) -> Result<JoinHandle<()>, zbus::Error> {
    let handle = thread::Builder::new()
        .name("theos-sessiond-presence".to_string())
        .spawn(move || {
            let result = zbus::block_on(async {
                let rule = MatchRule::builder()
                    .msg_type(Type::Signal)
                    .sender("org.freedesktop.DBus")
                    .interface("org.freedesktop.DBus")
                    .member("NameOwnerChanged")
                    .build()?;
                let capacity = NonZeroUsize::new(MAX_PRESENCE_EVENTS)
                    .ok_or(zbus::Error::Failure("empty presence queue".to_string()))?;
                let mut stream =
                    MessageStream::for_match_rule(rule, &connection, Some(capacity)).await?;
                let _ = ready.send(());

                loop {
                    let next_message = Box::pin(stream.next());
                    let Some(message) = (match select(next_message, &mut stop).await {
                        Either::Left((message, _)) => message,
                        Either::Right(_) => break,
                    }) else {
                        break;
                    };
                    let Ok(message) = message else {
                        continue;
                    };
                    let Some(signal) = fdo::NameOwnerChanged::from_message(message) else {
                        continue;
                    };
                    let Ok(arguments) = signal.args() else {
                        continue;
                    };
                    let Ok(program_id) = ProgramId::parse(arguments.name()) else {
                        continue;
                    };
                    let new_owner = arguments.new_owner().clone();
                    let live = Option::<zbus::names::UniqueName<'_>>::from(new_owner).is_some();
                    if sender
                        .try_send(Command::Presence { program_id, live })
                        .is_err()
                    {
                        eprintln!("theos-sessiond: presence command queue is full");
                    }
                }
                Ok::<(), zbus::Error>(())
            });
            if let Err(error) = result {
                eprintln!("theos-sessiond: presence watcher stopped: {error}");
            }
        })
        .map_err(|error| zbus::Error::Failure(error.to_string()))?;
    Ok(handle)
}

/// Cached wire-form values for each known namespace.
///
/// Architecture §15.5 requires repeated unchanged snapshots to avoid repeated
/// serialization. Only namespaces present in the registry can be cached, so a
/// client cannot grow this map by asking for arbitrary names. Structural
/// changes clear the cache; value changes invalidate their event namespaces.
#[derive(Default)]
struct SnapshotCache {
    fragments: BTreeMap<Namespace, WireMap>,
}

impl SnapshotCache {
    /// Builds any missing fragments for `namespaces` in one engine traversal.
    fn ensure(
        &mut self,
        engine: &Engine,
        namespaces: &BTreeSet<Namespace>,
    ) -> Result<(), ConfigError> {
        let known = engine
            .namespace_info()
            .into_iter()
            .map(|info| info.namespace)
            .collect::<BTreeSet<_>>();
        let missing = namespaces
            .intersection(&known)
            .filter(|namespace| !self.fragments.contains_key(*namespace))
            .cloned()
            .collect::<Vec<_>>();
        if missing.is_empty() {
            return Ok(());
        }

        let mut grouped = BTreeMap::<Namespace, ConfigMap>::new();
        for (path_text, value) in engine.snapshot().iter() {
            let Ok(path) = ConfigPath::parse(path_text) else {
                continue;
            };
            let Ok(namespace) = path.namespace() else {
                continue;
            };
            if missing.contains(&namespace) {
                grouped
                    .entry(namespace)
                    .or_default()
                    .insert(&path, value.clone());
            }
        }

        for namespace in missing {
            let values = grouped.remove(&namespace).unwrap_or_default();
            self.fragments
                .insert(namespace, config_map_to_wire(&values)?);
        }
        Ok(())
    }

    /// Returns the cached wire values for one namespace.
    fn fragment(&self, namespace: &Namespace) -> Option<&WireMap> {
        self.fragments.get(namespace)
    }

    /// Drops fragments that may have changed.
    fn invalidate(&mut self, namespaces: impl IntoIterator<Item = Namespace>) {
        for namespace in namespaces {
            self.fragments.remove(&namespace);
        }
    }

    /// Drops every fragment after a structural change.
    fn clear(&mut self) {
        self.fragments.clear();
    }
}

struct Worker {
    store: ConfigStore,
    connection: Connection,
    emitter: SignalEmitter<'static>,
    receiver: mpsc::Receiver<Command>,
    snapshot_cache: SnapshotCache,
    started_at: String,
}

impl Worker {
    fn new(
        store: ConfigStore,
        connection: Connection,
        emitter: SignalEmitter<'static>,
        receiver: mpsc::Receiver<Command>,
    ) -> Self {
        Self {
            store,
            connection,
            emitter,
            receiver,
            snapshot_cache: SnapshotCache::default(),
            started_at: unix_timestamp(),
        }
    }

    fn run(&mut self) {
        loop {
            let deadline = self.store.next_persistence_deadline();
            let received = match deadline {
                Some(deadline) => self
                    .receiver
                    .recv_timeout(deadline.saturating_duration_since(Instant::now())),
                None => self
                    .receiver
                    .recv()
                    .map_err(|_| mpsc::RecvTimeoutError::Disconnected),
            };
            match received {
                Ok(Command::Shutdown) => break,
                Ok(command) => {
                    self.handle(command);
                    self.tick_if_due();
                }
                Err(mpsc::RecvTimeoutError::Timeout) => self.tick_if_due(),
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            }
        }
        self.store.shutdown(Instant::now());
        self.emit_persisted_events();
    }

    fn tick_if_due(&mut self) {
        let Some(deadline) = self.store.next_persistence_deadline() else {
            return;
        };
        if Instant::now() < deadline {
            return;
        }
        if let Err(error) = self.store.tick(Instant::now()) {
            eprintln!(
                "theos-sessiond: persistence failed: {}",
                error.code.as_str()
            );
        }
        self.emit_persisted_events();
    }

    fn handle(&mut self, command: Command) {
        match command {
            Command::Snapshot { namespaces, reply } => {
                let result = self.snapshot(&namespaces);
                let _ = reply.send(result);
            }
            Command::Get { path, reply } => {
                let result = self.get(&path);
                let _ = reply.send(result);
            }
            Command::GetSchema { namespace, reply } => {
                let result = self.schema(&namespace);
                let _ = reply.send(result);
            }
            Command::GetLayers { path, reply } => {
                let result = self.layers(&path);
                let _ = reply.send(result);
            }
            Command::Set {
                path,
                value,
                options,
                reply,
            } => {
                let wait = options.wait_durable;
                let now = Instant::now();
                let applied = self.store.apply_set(path, value, options, now);
                self.respond_with_mutation(reply, applied, now, wait);
            }
            Command::SetMany {
                values,
                options,
                reply,
            } => {
                let wait = options.wait_durable;
                let now = Instant::now();
                let applied = self.store.apply_set_many(values, options, now);
                self.respond_with_mutation(reply, applied, now, wait);
            }
            Command::Reset {
                path,
                options,
                reply,
            } => {
                let wait = options.wait_durable;
                let now = Instant::now();
                let applied = self.store.apply_reset(path, options, now);
                self.respond_with_mutation(reply, applied, now, wait);
            }
            Command::Reload { reply } => {
                let result = self.reload(true);
                let _ = reply.send(result);
            }
            Command::HotReload | Command::WatcherRecovered => {
                let _ = self.reload(false);
            }
            Command::WatcherFailed => self.emit_watcher_failure(),
            Command::Flush { reply } => {
                let result = self.store.flush(Instant::now());
                self.emit_persisted_events();
                self.respond(reply, result);
            }
            Command::Register {
                program_id,
                schema,
                live,
                reply,
            } => {
                let namespace = schema.namespace.clone();
                let status_before = self.store.engine().status(&namespace);
                let result = self.store.register_schema(
                    &program_id,
                    schema,
                    SchemaOrigin::Registered,
                    live,
                    Instant::now(),
                );
                let status_changed =
                    result.is_ok() && self.store.engine().status(&namespace) != status_before;
                if status_changed {
                    self.snapshot_cache.invalidate([namespace.clone()]);
                }
                if let Ok(registration) = &result
                    && (status_changed || registration.revision.is_some())
                {
                    self.emit_meta_namespaces_changed();
                }
                let result = result.map(|registration| {
                    let revision = registration
                        .revision
                        .unwrap_or_else(|| self.store.engine().revision());
                    (revision, registration.events)
                });
                self.respond_with_events(reply, result);
            }
            Command::Unregister {
                namespace,
                sender,
                reply,
            } => {
                let result = self.unregister(&namespace, sender.as_deref());
                let _ = reply.send(result);
            }
            Command::Presence { program_id, live } => {
                let changed = self.store.set_program_presence(&program_id, live);
                if !changed.is_empty() {
                    self.snapshot_cache.invalidate(changed.iter().cloned());
                    self.emit_meta_namespaces_changed();
                }
            }
            Command::Shutdown => {}
        }
    }

    fn respond<T>(&mut self, reply: Reply<T>, result: Result<T, ConfigError>) {
        let revision = self.store.engine().revision();
        let result = result.map_err(|error| with_revision(error, revision));
        let _ = reply.send(result);
    }

    /// Sends durability signals before completing a request, then replies.
    fn finish_response<T>(&mut self, reply: Reply<T>, result: Result<T, ConfigError>) {
        self.emit_persisted_events();
        self.respond(reply, result);
    }

    /// Broadcasts a committed mutation before any waiting on durability.
    fn respond_with_mutation(
        &mut self,
        reply: Reply<(u64, bool)>,
        applied: Result<MutationResult, ConfigError>,
        now: Instant,
        wait_durable: bool,
    ) {
        match applied {
            Ok(mutation) => {
                self.emit_config_events(&mutation.events);
                let completed = self
                    .store
                    .complete_mutation(mutation, now, wait_durable)
                    .map(|result| (result.revision, result.durable));
                self.finish_response(reply, completed);
            }
            Err(error) => self.finish_response(reply, Err(error)),
        }
    }

    fn respond_with_events<T>(
        &mut self,
        reply: Reply<T>,
        result: Result<(T, Vec<ConfigChangedEvent>), ConfigError>,
    ) {
        match result {
            Ok((value, events)) => {
                self.emit_config_events(&events);
                self.finish_response(reply, Ok(value));
            }
            Err(error) => self.finish_response(reply, Err(error)),
        }
    }

    /// Assembles a snapshot from cached per-namespace wire fragments.
    ///
    /// Meta values are intentionally computed on every call because they
    /// include live lifecycle state. Unknown namespaces never enter the cache.
    fn snapshot(&mut self, namespaces: &[String]) -> Result<SnapshotData, ConfigError> {
        let wanted = namespaces
            .iter()
            .filter_map(|name| Namespace::parse(name).ok())
            .collect::<BTreeSet<_>>();
        let include_all = namespaces.is_empty();
        let include_meta = include_all || wanted.iter().any(Namespace::is_meta);
        let known = self
            .store
            .engine()
            .namespace_info()
            .into_iter()
            .map(|info| info.namespace)
            .collect::<BTreeSet<_>>();
        let selected = if include_all {
            known
        } else {
            wanted
                .intersection(&known)
                .cloned()
                .collect::<BTreeSet<_>>()
        };

        {
            let engine = self.store.engine();
            self.snapshot_cache.ensure(engine, &selected)?;
        }

        let mut data = WireMap::new();
        for namespace in &selected {
            if let Some(fragment) = self.snapshot_cache.fragment(namespace) {
                data.extend(fragment.clone());
            }
        }
        if include_meta {
            data.extend(self.meta_values()?);
        }
        ensure_snapshot_bound(&data)?;

        let mut namespace_revisions = BTreeMap::new();
        if include_meta {
            namespace_revisions.insert("meta".to_string(), self.store.engine().revision());
        }
        for info in self.store.engine().namespace_info() {
            if include_all || wanted.contains(&info.namespace) {
                namespace_revisions.insert(
                    info.namespace.as_str().to_string(),
                    self.store.engine().namespace_revision(&info.namespace),
                );
            }
        }
        Ok(SnapshotData {
            instance_id: self.store.engine().instance_id().to_string(),
            revision: self.store.engine().revision(),
            namespace_revisions,
            data,
        })
    }

    fn get(&self, path: &ConfigPath) -> Result<(u64, Value), ConfigError> {
        if let Some(value) = self.meta_value(path)? {
            return Ok((self.store.engine().revision(), value));
        }
        let namespace = path.namespace()?;
        let value =
            self.store.engine().get(path).ok_or_else(|| {
                ConfigError::unknown_key(format!("unknown key {}", path.as_str()))
            })?;
        Ok((
            self.store.engine().namespace_revision(&namespace),
            value.clone(),
        ))
    }

    fn schema(&self, namespace: &Namespace) -> Result<WireMap, ConfigError> {
        if namespace.is_meta() {
            return Ok(WireMap::new());
        }
        let schema = self
            .store
            .engine()
            .registry()
            .schema(namespace)
            .ok_or_else(|| {
                ConfigError::unknown_key(format!("no schema for namespace {}", namespace.as_str()))
            })?;
        schema_to_wire(&schema.schema)
    }

    fn layers(&self, path: &ConfigPath) -> Result<WireMap, ConfigError> {
        let LayerValues {
            default,
            user,
            override_value,
        } = if path.namespace().is_ok_and(|namespace| namespace.is_meta()) {
            let value = self
                .meta_value(path)?
                .unwrap_or(Value::String(String::new()));
            LayerValues {
                default: Some(value),
                user: None,
                override_value: None,
            }
        } else {
            self.store.engine().layers_for(path)
        };
        let mut result = WireMap::new();
        for (name, value) in [
            ("default", default),
            ("user", user),
            ("override", override_value),
        ] {
            let mut layer = WireMap::new();
            if let Some(value) = value {
                layer.insert(path.as_str().to_string(), owned_variant_from_value(&value)?);
            }
            result.insert(name.to_string(), zbus::OwnedVariant::from(layer));
        }
        Ok(result)
    }

    /// Runs one transactional reload.
    ///
    /// An explicit D-Bus `Reload` always announces completion. A notification
    /// driven reload only announces an observable change, per architecture §14.2.
    fn reload(&mut self, announce_noop: bool) -> Result<(), ConfigError> {
        let metadata_before = self.meta_namespaces_value();
        let shadowed_before = self.store.engine().shadowed_paths();
        let revision_before = self.store.engine().revision();
        let result = match self.store.reload() {
            Ok(result) => result,
            Err(error) => {
                let code = error.code.as_str();
                self.emit_reload_failure(code, code);
                return Err(with_revision(error, revision_before));
            }
        };
        // A reload can replace system schemas and dormant namespaces without
        // producing value events, so a full clear is the safe invalidation.
        self.snapshot_cache.clear();
        self.emit_config_events(&result.events);
        if self.meta_namespaces_value() != metadata_before {
            self.emit_meta_namespaces_changed();
        }
        // Architecture §14 stops after an identical reload. Shadowed paths are
        // part of the observable reload result, so they are compared too.
        if announce_noop
            || result.revision != revision_before
            || result.shadowed_paths != shadowed_before
        {
            let namespaces = self
                .store
                .engine()
                .namespace_info()
                .into_iter()
                .filter(|info| info.status == NamespaceStatus::Active)
                .map(|info| info.namespace.as_str().to_string())
                .collect::<Vec<_>>();
            let shadowed = result
                .shadowed_paths
                .iter()
                .map(|path| path.as_str().to_string())
                .collect::<Vec<_>>();
            self.emit_signal(
                CONFIG_INTERFACE,
                "ConfigReloaded",
                &(result.revision, namespaces, shadowed),
            );
        }
        self.emit_persisted_events();
        Ok(())
    }

    fn emit_reload_failure(&mut self, code: &str, detail: &str) {
        let revision = self.store.engine().revision();
        self.emit_signal(
            CONFIG_INTERFACE,
            "ConfigReloadFailed",
            &(code, format!("{detail}; current_revision={revision}")),
        );
    }

    fn emit_watcher_failure(&mut self) {
        self.emit_reload_failure(
            ErrorCode::ReloadFailed.as_str(),
            "configuration watcher failed",
        );
    }

    fn unregister(
        &mut self,
        namespace: &Namespace,
        sender: Option<&str>,
    ) -> Result<(), ConfigError> {
        let Some(info) = self
            .store
            .engine()
            .namespace_info()
            .into_iter()
            .find(|info| &info.namespace == namespace)
        else {
            return Ok(());
        };
        let Some(sender) = sender else {
            return Err(ConfigError::namespace_conflict(
                "Unregister requires a bus caller".to_string(),
            ));
        };
        let name = BusName::try_from(info.owner.as_str()).map_err(|_| {
            ConfigError::namespace_conflict("namespace owner is not a bus name".to_string())
        })?;
        let owner = zbus::block_on(async {
            let proxy = fdo::DBusProxy::new(&self.connection).await?;
            proxy.get_name_owner(name).await
        })
        .map_err(|_| {
            ConfigError::namespace_conflict("caller does not own the namespace".to_string())
        })?;
        if owner.as_str() != sender {
            return Err(ConfigError::namespace_conflict(
                "caller does not own the namespace".to_string(),
            ));
        }
        let changed = self.store.set_program_presence(&info.owner, false);
        if !changed.is_empty() {
            self.snapshot_cache.invalidate(changed.iter().cloned());
            self.emit_meta_namespaces_changed();
        }
        Ok(())
    }

    fn meta_values(&self) -> Result<WireMap, ConfigError> {
        let mut values = WireMap::new();
        values.insert(
            "meta.protocol_version".to_string(),
            owned_variant_from_value(&Value::String(PROTOCOL_VERSION.to_string()))?,
        );
        values.insert(
            "meta.daemon_version".to_string(),
            owned_variant_from_value(&Value::String(env!("CARGO_PKG_VERSION").to_string()))?,
        );
        values.insert(
            "meta.instance_id".to_string(),
            owned_variant_from_value(&Value::String(
                self.store.engine().instance_id().to_string(),
            ))?,
        );
        values.insert(
            "meta.started_at".to_string(),
            owned_variant_from_value(&Value::String(self.started_at.clone()))?,
        );
        values.insert(
            "meta.capabilities".to_string(),
            owned_variant_from_value(&Value::Array(
                ["config", "registry", "persistence"]
                    .iter()
                    .map(|name| Value::String((*name).to_string()))
                    .collect(),
            ))?,
        );
        values.insert(
            "meta.namespaces".to_string(),
            owned_variant_from_value(&self.meta_namespaces_value())?,
        );
        let mut persistence = BTreeMap::new();
        persistence.insert(
            "status".to_string(),
            Value::String(self.store.persistence_status().as_str().to_string()),
        );
        persistence.insert(
            "durable_revision".to_string(),
            Value::Integer(self.store.durable_revision() as i64),
        );
        persistence.insert("dirty".to_string(), Value::Bool(self.store.is_dirty()));
        if let Some(error) = self.store.last_error() {
            persistence.insert(
                "last_error_code".to_string(),
                Value::String(error.code.as_str().to_string()),
            );
        }
        values.insert(
            "meta.persistence".to_string(),
            owned_variant_from_value(&Value::Object(persistence))?,
        );
        Ok(values)
    }

    /// Builds the full namespace map, including namespaces with no valid schema.
    ///
    /// A dormant namespace has no recorded owner or schema version, so the wire
    /// form uses an empty owner and version zero. Its stored values remain
    /// hidden from configuration reads and events.
    fn meta_namespaces_value(&self) -> Value {
        let engine = self.store.engine();
        let mut namespaces = BTreeMap::new();
        for info in engine.namespace_info() {
            let mut entry = BTreeMap::new();
            entry.insert(
                "owner".to_string(),
                Value::String(info.owner.as_str().to_string()),
            );
            entry.insert(
                "status".to_string(),
                Value::String(info.status.as_str().to_string()),
            );
            entry.insert(
                "schema_version".to_string(),
                Value::Integer(info.schema_version as i64),
            );
            namespaces.insert(info.namespace.as_str().to_string(), Value::Object(entry));
        }
        for namespace in engine.dormant_namespaces() {
            let mut entry = BTreeMap::new();
            entry.insert("owner".to_string(), Value::String(String::new()));
            entry.insert("status".to_string(), Value::String("dormant".to_string()));
            entry.insert("schema_version".to_string(), Value::Integer(0));
            namespaces.insert(namespace.as_str().to_string(), Value::Object(entry));
        }
        Value::Object(namespaces)
    }

    /// Announces a metadata-only change without advancing the config revision.
    fn emit_meta_namespaces_changed(&mut self) {
        let Ok(path) = ConfigPath::parse("meta.namespaces") else {
            return;
        };
        let Ok(namespace) = Namespace::parse("meta") else {
            return;
        };
        let changes = ConfigMap::from_entries([(path, self.meta_namespaces_value())]);
        let revision = self.store.engine().revision();
        let event = ConfigChangedEvent {
            namespace,
            instance_id: self.store.engine().instance_id().to_string(),
            from_revision: revision,
            to_revision: revision,
            origin: ChangeOrigin::System,
            changes,
            removed: Vec::new(),
        };
        self.emit_config_events(&[event]);
    }

    fn meta_value(&self, path: &ConfigPath) -> Result<Option<Value>, ConfigError> {
        let Ok(namespace) = path.namespace() else {
            return Ok(None);
        };
        if !namespace.is_meta() {
            return Ok(None);
        }
        let key = path.as_str().to_string();
        let variant = self.meta_values()?.remove(&key);
        variant.map(|value| value_from_variant(&value)).transpose()
    }

    fn emit_config_events(&mut self, events: &[ConfigChangedEvent]) {
        self.snapshot_cache
            .invalidate(events.iter().map(|event| event.namespace.clone()));
        for event in events {
            let changes = match config_map_to_wire(&event.changes) {
                Ok(changes) => changes,
                Err(error) => {
                    eprintln!(
                        "theos-sessiond: cannot encode ConfigChanged payload: {}",
                        error.code.as_str()
                    );
                    continue;
                }
            };
            let removed = event
                .removed
                .iter()
                .map(|path| path.as_str().to_string())
                .collect::<Vec<_>>();
            self.emit_signal(
                CONFIG_INTERFACE,
                "ConfigChanged",
                &(
                    event.namespace.as_str().to_string(),
                    event.instance_id.clone(),
                    event.from_revision,
                    event.to_revision,
                    event.origin.as_str().to_string(),
                    changes,
                    removed,
                ),
            );
        }
    }

    fn emit_persisted_events(&mut self) {
        for event in self.store.take_persisted_events() {
            let PersistedEvent {
                instance_id,
                durable_revision,
            } = event;
            self.emit_signal(
                CONFIG_INTERFACE,
                "Persisted",
                &(instance_id, durable_revision),
            );
        }
    }

    fn emit_signal<S>(&self, interface: &str, name: &str, body: &S)
    where
        S: serde::Serialize + zbus::DynamicType,
    {
        if let Err(error) = zbus::block_on(self.emitter.emit(interface, name, body)) {
            eprintln!("theos-sessiond: cannot emit {name}: {error}");
        }
    }
}

fn with_revision(error: ConfigError, revision: u64) -> ConfigError {
    let message = match error.code {
        ErrorCode::PersistenceFailed => "persistence failed".to_string(),
        ErrorCode::ReloadFailed => "reload failed".to_string(),
        _ => error.message,
    };
    ConfigError::new(
        error.code,
        format!("{message}; current_revision={revision}"),
    )
}

fn unix_timestamp() -> String {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
        .to_string()
}

#[derive(Clone)]
struct ManagerInterface {
    client: Client,
}

impl ManagerInterface {
    fn new(client: Client) -> Self {
        Self { client }
    }
}

#[zbus::interface(name = "org.theos.Session1.Manager", spawn = false)]
impl ManagerInterface {
    #[zbus(out_args("instance_id", "revision", "namespace_revisions", "data"))]
    async fn get_snapshot(
        &self,
        namespaces: Vec<String>,
    ) -> Result<(String, u64, BTreeMap<String, u64>, WireMap), SessionError> {
        ensure_namespace_filter_bound("snapshot namespaces", &namespaces)?;
        let snapshot = self
            .client
            .request(|reply| Command::Snapshot { namespaces, reply })
            .await?;
        Ok((
            snapshot.instance_id,
            snapshot.revision,
            snapshot.namespace_revisions,
            snapshot.data,
        ))
    }

    #[zbus(out_args("revision", "value"))]
    async fn get(&self, path: String) -> Result<(u64, zbus::OwnedVariant), SessionError> {
        let path = ConfigPath::parse(&path)?;
        let (revision, value) = self
            .client
            .request(|reply| Command::Get { path, reply })
            .await?;
        Ok((revision, owned_variant_from_value(&value)?))
    }

    #[zbus(out_args("schema"))]
    async fn get_schema(&self, namespace: String) -> Result<WireMap, SessionError> {
        let namespace = Namespace::parse(&namespace)?;
        self.client
            .request(|reply| Command::GetSchema { namespace, reply })
            .await
    }

    #[zbus(out_args("layers"))]
    async fn get_layers(&self, path: String) -> Result<WireMap, SessionError> {
        let path = ConfigPath::parse(&path)?;
        self.client
            .request(|reply| Command::GetLayers { path, reply })
            .await
    }
}

#[derive(Clone)]
struct ConfigInterface {
    client: Client,
}

impl ConfigInterface {
    fn new(client: Client) -> Self {
        Self { client }
    }
}

#[zbus::interface(name = "org.theos.Session1.Config", spawn = false)]
impl ConfigInterface {
    #[zbus(out_args("revision", "durable"))]
    async fn set(
        &self,
        path: String,
        value: zbus::OwnedVariant,
        options: WireMap,
    ) -> Result<(u64, bool), SessionError> {
        let path = ConfigPath::parse(&path)?;
        ensure_request_bound("Set value", &value)?;
        ensure_wire_map_bound("Set options", &options)?;
        let value = value_from_variant(&value)?;
        let options = mutation_options_from_wire(&options)?;
        self.client
            .request(move |reply| Command::Set {
                path,
                value,
                options,
                reply,
            })
            .await
    }

    #[zbus(out_args("revision", "durable"))]
    async fn set_many(
        &self,
        values: WireMap,
        options: WireMap,
    ) -> Result<(u64, bool), SessionError> {
        ensure_wire_map_bound("SetMany values", &values)?;
        ensure_wire_map_bound("SetMany options", &options)?;
        let mut decoded = BTreeMap::new();
        for (path, value) in values {
            decoded.insert(ConfigPath::parse(&path)?, value_from_variant(&value)?);
        }
        let options = mutation_options_from_wire(&options)?;
        self.client
            .request(move |reply| Command::SetMany {
                values: decoded,
                options,
                reply,
            })
            .await
    }

    #[zbus(out_args("revision", "durable"))]
    async fn reset(&self, path: String, options: WireMap) -> Result<(u64, bool), SessionError> {
        let path = ConfigPath::parse(&path)?;
        ensure_wire_map_bound("Reset options", &options)?;
        let options = mutation_options_from_wire(&options)?;
        self.client
            .request(move |reply| Command::Reset {
                path,
                options,
                reply,
            })
            .await
    }

    async fn reload(&self) -> Result<(), SessionError> {
        self.client.request(|reply| Command::Reload { reply }).await
    }

    #[zbus(out_args("durable_revision"))]
    async fn flush(&self) -> Result<u64, SessionError> {
        self.client.request(|reply| Command::Flush { reply }).await
    }

    #[zbus(signal)]
    async fn config_changed(
        #[zbus(signal_emitter)] emitter: &SignalEmitter<'_>,
        namespace: String,
        instance_id: String,
        from_revision: u64,
        to_revision: u64,
        origin: String,
        changes: WireMap,
        removed: Vec<String>,
    ) -> zbus::Result<()>;

    #[zbus(signal)]
    async fn persisted(
        #[zbus(signal_emitter)] emitter: &SignalEmitter<'_>,
        instance_id: String,
        durable_revision: u64,
    ) -> zbus::Result<()>;

    #[zbus(signal)]
    async fn config_reloaded(
        #[zbus(signal_emitter)] emitter: &SignalEmitter<'_>,
        revision: u64,
        namespaces: Vec<String>,
        shadowed_paths: Vec<String>,
    ) -> zbus::Result<()>;

    #[zbus(signal)]
    async fn config_reload_failed(
        #[zbus(signal_emitter)] emitter: &SignalEmitter<'_>,
        code: String,
        message: String,
    ) -> zbus::Result<()>;
}

#[derive(Clone)]
struct RegistryInterface {
    client: Client,
}

impl RegistryInterface {
    fn new(client: Client) -> Self {
        Self { client }
    }
}

#[zbus::interface(name = "org.theos.Session1.Registry", spawn = false)]
impl RegistryInterface {
    #[zbus(out_args("revision"))]
    async fn register(
        &self,
        program_id: String,
        namespace: String,
        schema: WireMap,
        #[zbus(header)] header: Header<'_>,
        #[zbus(connection)] connection: &Connection,
    ) -> Result<u64, SessionError> {
        ensure_wire_map_bound("Register schema", &schema)?;
        let expected = Namespace::parse(&namespace)?;
        let decoded = schema_from_wire(&schema)?;
        if decoded.namespace != expected {
            return Err(SessionError::NamespaceConflict(format!(
                "schema namespace {} does not match the requested namespace",
                expected.as_str()
            )));
        }
        let program = verify_program_owner(&header, connection, &program_id).await?;
        let live = header.sender().is_some();
        self.client
            .request(move |reply| Command::Register {
                program_id: program,
                schema: decoded,
                live,
                reply,
            })
            .await
    }

    async fn unregister(
        &self,
        namespace: String,
        #[zbus(header)] header: Header<'_>,
    ) -> Result<(), SessionError> {
        let namespace = Namespace::parse(&namespace)?;
        let sender = header.sender().map(|sender| sender.to_string());
        self.client
            .request(move |reply| Command::Unregister {
                namespace,
                sender,
                reply,
            })
            .await
    }
}

async fn verify_program_owner(
    header: &Header<'_>,
    connection: &Connection,
    program_id: &str,
) -> Result<ProgramId, SessionError> {
    let program = ProgramId::parse(program_id).map_err(|error| {
        SessionError::NamespaceConflict(format!("invalid program_id: {}", error.code.as_str()))
    })?;
    let name = BusName::try_from(program_id)
        .map_err(|_| SessionError::NamespaceConflict("invalid bus name".to_string()))?;
    let proxy = fdo::DBusProxy::new(connection)
        .await
        .map_err(SessionError::ZBus)?;
    let owner = proxy.get_name_owner(name).await.map_err(|_| {
        SessionError::NamespaceConflict("caller does not own program_id".to_string())
    })?;
    if header.sender().map(|sender| sender.as_str()) != Some(owner.as_str()) {
        return Err(SessionError::NamespaceConflict(
            "caller does not own program_id".to_string(),
        ));
    }
    Ok(program)
}

#[cfg(test)]
mod hardening_tests {
    use super::*;
    use crate::schema::{KeyDefinition, ValueKind};

    #[test]
    fn snapshot_cache_only_caches_known_namespaces() {
        let engine = engine_with_two_namespaces();
        let panel = Namespace::parse("config.panel").expect("panel namespace");
        let osd = Namespace::parse("config.osd").expect("osd namespace");
        let unknown = Namespace::parse("config.unknown").expect("unknown namespace");
        let selected = BTreeSet::from([panel.clone(), osd.clone(), unknown.clone()]);

        let mut cache = SnapshotCache::default();
        cache.ensure(&engine, &selected).expect("fragments build");

        assert!(
            cache
                .fragment(&panel)
                .is_some_and(|fragment| fragment.contains_key("config.panel.height"))
        );
        assert!(
            cache
                .fragment(&osd)
                .is_some_and(|fragment| fragment.contains_key("config.osd.duration"))
        );
        assert!(cache.fragment(&unknown).is_none());

        let osd_fragment = cache.fragment(&osd).expect("osd fragment").clone();
        cache.invalidate([panel.clone()]);
        assert!(cache.fragment(&panel).is_none());
        assert_eq!(cache.fragment(&osd), Some(&osd_fragment));

        cache.ensure(&engine, &selected).expect("fragment rebuilds");
        assert!(cache.fragment(&panel).is_some());
        assert_eq!(cache.fragment(&osd), Some(&osd_fragment));
    }

    #[test]
    fn bounded_command_queue_rejects_excess_requests() {
        let (sender, receiver) = mpsc::sync_channel(MAX_PENDING_COMMANDS);
        let client = Client { sender };

        for _ in 0..MAX_PENDING_COMMANDS {
            let (reply, _) = oneshot::channel();
            client
                .sender
                .send(Command::Flush { reply })
                .expect("queue accepts its bound");
        }
        let error = zbus::block_on(client.request(|reply| Command::Flush { reply }))
            .expect_err("one more request is rejected");
        assert_eq!(error.code(), "RATE_LIMITED");

        for _ in 0..MAX_PENDING_COMMANDS {
            let Ok(Command::Flush { reply }) = receiver.recv() else {
                panic!("only flush commands were queued");
            };
            let _ = reply.send(Ok(1));
        }
    }

    fn engine_with_two_namespaces() -> Engine {
        let mut engine = Engine::new();
        for (namespace, owner, key, default) in [
            ("config.panel", "org.theos.panel", "height", 32),
            ("config.osd", "org.theos.osd", "duration", 1200),
        ] {
            let schema = Schema {
                schema_version: 1,
                namespace: Namespace::parse(namespace).expect("valid namespace"),
                owner: ProgramId::parse(owner).expect("valid program"),
                custom: false,
                keys: BTreeMap::from([(
                    key.to_string(),
                    KeyDefinition::new(ValueKind::Int, Value::Integer(default)),
                )]),
                renames: BTreeMap::new(),
            };
            engine
                .register_schema(
                    &ProgramId::parse(owner).expect("valid program"),
                    schema,
                    SchemaOrigin::Registered,
                    true,
                )
                .expect("schema registers");
        }
        engine
    }
}
