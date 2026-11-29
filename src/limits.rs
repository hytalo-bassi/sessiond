//! Named resource limits from the architecture specification.
//!
//! These constants are implementation starting points, not protocol constants.
//! Tests use the constants directly so a limit change is visible as a behavior
//! change rather than an unexplained magic number.

use std::num::NonZeroUsize;
use std::time::Duration;

/// Maximum dotted path length in bytes (architecture §5.2 and §15.2).
pub const MAX_PATH_BYTES: usize = 256;

/// Maximum user YAML file size (architecture §7.1).
pub const MAX_USER_FILE_BYTES: usize = 1024 * 1024;

/// Maximum nesting depth of the user YAML file (architecture §7.1).
pub const MAX_USER_FILE_DEPTH: usize = 32;

/// Maximum size of one custom value (architecture §6.4).
pub const MAX_CUSTOM_VALUE_BYTES: usize = 16 * 1024;

/// Maximum nesting depth of a custom value (architecture §6.4).
pub const MAX_CUSTOM_VALUE_DEPTH: usize = 8;

/// Maximum number of custom keys in one namespace (architecture §6.4).
pub const MAX_CUSTOM_KEYS_PER_NAMESPACE: usize = 256;

/// Maximum total size of `overrides.json` (architecture §6.4).
pub const MAX_OVERRIDES_FILE_BYTES: usize = 256 * 1024;

/// Maximum size of one schema file (architecture §6.4).
pub const MAX_SCHEMA_FILE_BYTES: usize = 64 * 1024;

/// Maximum number of registered namespaces (architecture §15.2).
pub const MAX_REGISTERED_NAMESPACES: usize = 128;

/// Trailing debounce before a normal overrides write (architecture §13).
pub const PERSISTENCE_DEBOUNCE: Duration = Duration::from_millis(350);

/// Longest time a continuously changing layer may remain unpersisted (architecture §13).
pub const MAX_PERSISTENCE_DELAY: Duration = Duration::from_secs(5);

/// First retry delay after a failed persistence attempt (architecture §12.4).
pub const MIN_PERSISTENCE_RETRY: Duration = Duration::from_secs(1);

/// Upper bound for exponential persistence backoff (architecture §12.4).
pub const MAX_PERSISTENCE_RETRY: Duration = Duration::from_secs(60);

/// Trailing debounce for hot reload after a file notification (architecture §14.2).
///
/// Editors commonly emit several events for one save. A short trailing window
/// lets them settle without making the user's change appear delayed.
pub const HOT_RELOAD_DEBOUNCE: Duration = Duration::from_millis(250);

/// Longest time rapid file changes may delay one hot reload (architecture §3).
///
/// Without this bound, a continuous writer could postpone reload indefinitely.
pub const MAX_HOT_RELOAD_DELAY: Duration = Duration::from_secs(5);

/// Delay before retrying after the configuration watcher fails.
///
/// Recovery is event-driven and bounded: a failed watch is retried on this
/// schedule until the directory can be watched again.
pub const WATCHER_RETRY_DELAY: Duration = Duration::from_millis(250);

/// Fixed inotify read buffer size.
///
/// Events are drained until the descriptor reports "would block", so this
/// bounds one syscall without bounding the number of events processed.
pub const INOTIFY_READ_BUFFER_BYTES: usize = 4096;

/// Maximum YAML parser nodes for one user file.
///
/// A node is a scalar or collection start. This bound keeps parser memory
/// predictable for a 1 MiB file while allowing tens of thousands of leaves.
pub const MAX_YAML_NODES: usize = 32_768;

/// Maximum YAML parser events for one user file.
///
/// Each node produces a small fixed number of events; this is about twice the
/// node budget and leaves room for document and mapping boundaries.
pub const MAX_YAML_EVENTS: usize = 65_536;

/// Maximum bytes in one YAML scalar.
///
/// The whole file is already capped by [`MAX_USER_FILE_BYTES`]; this prevents
/// a single scalar from consuming the entire parser budget.
pub const MAX_YAML_SCALAR_BYTES: usize = 64 * 1024;

/// Queue capacity for each D-Bus match stream used by a synchronizing client.
///
/// The bus owns delivery queues; this bound keeps one client's local buffer
/// predictable. Overflow is recovered through revision chains, not by polling.
pub const SYNC_MATCH_QUEUE_SIZE: NonZeroUsize =
    NonZeroUsize::new(16).expect("nonzero match stream queue");

/// Maximum number of `ConfigChanged` events buffered during synchronization.
///
/// A client installs match rules before requesting its snapshot. Events that
/// arrive in that window are held here; an overflow is treated as a gap and
/// forces a fresh snapshot instead of silently dropping events.
pub const MAX_SYNC_BUFFERED_EVENTS: usize = 64;

/// Maximum consecutive resynchronization attempts for one event.
///
/// A malformed or inconsistent event stream must not spin forever. A failed
/// attempt is retried with a fresh snapshot up to this bound.
pub const MAX_SYNC_RESYNC_ATTEMPTS: usize = 3;

/// Maximum consecutive reconnection attempts after a stream ends.
///
/// This bounds recovery work without introducing polling: every attempt is
/// driven by an observed disconnect or failure.
pub const MAX_SYNC_RECONNECT_ATTEMPTS: usize = 3;
