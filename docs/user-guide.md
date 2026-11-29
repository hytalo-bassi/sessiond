# `theos-sessiond` user guide

This guide explains how to use the implemented Theos Session Manager code. The
authoritative behavioral specification is [`architecture.md`](architecture.md);
this guide describes the current implementation only. For a single operational
reference covering the D-Bus API, daemon start and stop, testing, and application
integration, see [`dbus-daemon-guide.md`](dbus-daemon-guide.md).

Date: 2026-11-28. Protocol version: `1`.

## What the program is

`theos-sessiond` is a session-level configuration service. A single owner —
the daemon — holds the effective configuration in memory, validates every
change, exposes it over native D-Bus types, and writes only daemon-owned state
files. Clients read configuration or subscribe to changes through that public
API. Clients do not parse the user's YAML file or the schema files themselves.

The crate currently provides:

- a Rust library with the configuration engine, persistence state machine,
  schema registry, D-Bus service adapter, and a reusable synchronization
  client;
- a standalone `theos-sessiond` daemon executable and a `theosctl` command-line
  client, both using the public D-Bus API;
- a D-Bus activation file and `Type=dbus` systemd user service for on-demand
  startup;
- a Linux inotify hot-reload watcher;
- bounded queues and payload checks, cache-backed snapshots, and failure
  recovery.

## What the program is not

- It does not ship a system-wide package or a set of default schemas. The
  per-user installer places binaries, the D-Bus activation file, and the
  systemd user unit under a chosen prefix; schemas and deployment policy remain
  with the distribution.
- It does not launch or manage the applications whose configuration it stores.
- It does not provide runtime `state.*` providers; those are deferred by the
  architecture.
- It does not give clients arbitrary filesystem, shell, network, or database
  access.
- It is not a hostile-user security boundary. Authorization means "a peer on
  the same user session bus".

See [`limitations.md`](limitations.md) for the complete list.

## Architecture in brief

```text
schemas (system + state) ─┐
user config.yaml ─────────┼─> effective configuration ─> D-Bus clients
daemon overrides.json ────┘          │
                                     ├─> ConfigChanged and other signals
                                     └─> debounced atomic writes
```

The effective configuration is built as
`defaults < user config < overrides`:

1. System and registered schema files provide defaults, types, constraints,
   owners, and writable flags.
2. The user's `config.yaml` supplies personal values.
3. Daemon-owned `overrides.json` stores runtime mutations.

An override hides the user value for the same path. That path is reported as
shadowed until `theosctl reset <path>` removes the override.

Changes are **applied** in memory and broadcast before they are **durable**.
`theosctl set` reports both `revision` and `durable`; use `--wait-durable` when
a script must know that bytes reached disk. See
[`cli.md`](cli.md) for command output details.

## Requirements

- Rust 1.89 or newer. The pinned `serde-saphyr` dependency requires it.
- Linux for hot reload: the watcher uses inotify through `libc`.
- A D-Bus session bus is needed when running the service or using `theosctl`.
- `dbus-daemon` on `PATH` is needed for the D-Bus integration tests, but a real
  desktop environment is not.

No Tokio dependency is used. The service uses zbus's built-in runtime and a
small number of worker threads.

## Build

From the repository root:

```sh
cargo build --manifest-path sessiond/Cargo.toml
```

This produces the library, `sessiond/target/debug/theosctl`, and
`sessiond/target/debug/theos-sessiond`. To build release binaries:

```sh
cargo build --release --manifest-path sessiond/Cargo.toml
```

Useful checks:

```sh
cargo test --manifest-path sessiond/Cargo.toml -- --test-threads=1
cargo fmt --manifest-path sessiond/Cargo.toml --all -- --check
cargo clippy --manifest-path sessiond/Cargo.toml --all-targets -- -D warnings
```

## Standalone daemon

The `theos-sessiond` binary is the normal production entry point. Launch it on
the session bus after setting the XDG paths described below:

```sh
theos-sessiond
```

Options:

| Option | Meaning |
| --- | --- |
| `--system-schema-dir <DIR>` | Read shipped schemas from `DIR` instead of `/usr/share/theos/schemas.d`. |
| `-h`, `--help` | Show usage without connecting to D-Bus. |
| `-V`, `--version` | Show the version without connecting to D-Bus. |

Startup is ordered: arguments are parsed, `SIGTERM` and `SIGINT` are blocked,
store paths are resolved, the session bus connection is created, the store and
workers are initialized, all three interfaces are registered, and only then is
`org.theos.Session1` requested. This lets clients treat a visible name as
ready state. Every failure before that point is reported on stderr and exits
without acquiring the name.

The name acquisition policy uses `DO_NOT_QUEUE` without replacement flags.
A second daemon therefore exits with code `3` and reports that the name is
already owned; it does not steal the name from a healthy daemon or wait in a
hidden queue. Other startup or service failures exit with code `1`, and usage
errors exit with code `2`.

`SIGTERM` and `SIGINT` are handled by the main thread. Either one stops the
watchers, gives the store worker a final flush, releases the bus name by
exiting, and returns exit code `0`. This is the orderly stop to use from a
session manager or a `Type=dbus` systemd user service.

The daemon operates independently of `theosctl`: clients may be started before
or after it, and `theosctl` is only one possible D-Bus peer.

## D-Bus activation

Install the activation definition with:

```sh
make install-sessiond PREFIX=$HOME/.local
```

The installer writes these files:

| Purpose | Default path |
| --- | --- |
| Daemon and client binaries | `$PREFIX/bin/theos-sessiond`, `$PREFIX/bin/theosctl` |
| D-Bus activation file | `$XDG_DATA_HOME/dbus-1/services/org.theos.Session1.service` |
| systemd user unit | `$XDG_DATA_HOME/systemd/user/theos-sessiond.service` |

The activation file contains `Name=org.theos.Session1` and an absolute
`Exec=$PREFIX/bin/theos-sessiond`. It also references
`SystemdService=theos-sessiond.service`; a session bus without systemd
activation launches the `Exec` command directly. The unit uses `Type=dbus`,
`BusName=org.theos.Session1`, and does not restart exit code `3`.

After installation, reload the session bus and run
`systemctl --user daemon-reload`. A client can then request the service without
starting it manually:

```sh
theosctl get config.panel.height
```

If no process owns the name, the bus starts the daemon and delivers the method
call once it acquires the name. If another process already owns the name, the
bus routes the call there and does not start a second process. A manually
launched duplicate still exits with code `3`.

Activation failures are returned to the caller as D-Bus errors. A daemon that
fails before name acquisition exits with code `1`, leaving no service owner.
After an orderly `SIGTERM` or `SIGINT`, the name is free again and the next
client request activates a new process. That process reads durable state from
the previous lifetime; the instance ID changes, so synchronizing clients must
use a fresh snapshot.

`DESTDIR` and the explicit `DBUS_SERVICES_DIR` and `SYSTEMD_USER_DIR` variables
support staged packaging. Generated service files always contain the final
`BINDIR`, never the staging prefix.

## Embedding the service

An application can own the process and D-Bus connection itself. The simplest
service entry point is `serve(paths)`, which connects to the session bus and
blocks until shutdown:

```rust
use theos_sessiond::{StorePaths, serve};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let paths = StorePaths::from_environment()?;
    serve(paths)?;
    Ok(())
}
```

`StorePaths::from_environment()` resolves the XDG directories listed below.
Callers that need explicit directories can use `StorePaths::new` and
`StorePaths::with_system_schema_dir`.

For an existing connection, use `serve_on`:

```rust
use theos_sessiond::{StorePaths, serve_on};

let paths = StorePaths::from_environment()?;
let connection = zbus::block_on(zbus::connection::Builder::session()?.build())?;
serve_on(connection, paths)?;
```

For full control over shutdown, use `SessionDaemon`:

```rust
use theos_sessiond::{SessionDaemon, StorePaths};

let daemon = SessionDaemon::start(connection, paths)?;
daemon.run();     // blocks until shutdown() is called from another owner
```

Call `SessionDaemon::shutdown()` to stop the watcher, stop the presence
watcher, and give the store worker one final flush. Dropping the handle does
not stop the worker. Embedding applications must provide their own signal
handling if they want the standalone daemon's termination behavior.

## Files and paths

| Purpose | Path |
| --- | --- |
| User-edited YAML | `$XDG_CONFIG_HOME/theos/config.yaml`, fallback `$HOME/.config/theos/config.yaml` |
| Daemon overrides | `$XDG_STATE_HOME/theos/overrides.json`, fallback `$HOME/.local/state/theos/overrides.json` |
| Registered schemas | `$XDG_STATE_HOME/theos/schemas.d/`, fallback `$HOME/.local/state/theos/schemas.d/` |
| Shipped schemas | `/usr/share/theos/schemas.d/` |

The daemon never edits the user's YAML file. It creates the state and schema
directories, writes daemon-owned JSON atomically, and may quarantine corrupt
files or copy aside externally modified overrides.

### User YAML

```yaml
schema_version: 1
config:
  theme:
    name: dark
    accent: '#89b4fa'   # quote colors: a bare # starts a comment
  panel:
    height: 32
    position: top
    enabled: true
  osd:
    duration: 1200
```

Rules that most often affect users:

- YAML 1.2 core schema: `yes`, `no`, `on`, and `off` are strings, not booleans.
- No anchors, aliases, custom tags, or duplicate keys.
- Strict typing: strings are not coerced into numbers or booleans.
- A missing file is valid; schema defaults apply.
- The complete file is validated before it becomes active. An invalid edit
  leaves the active configuration unchanged and emits `ConfigReloadFailed`.
- The file is capped at 1 MiB with a nesting depth of 32.

### Schema files

Schemas are JSON files named `<namespace>.json`. They define defaults and
validation rules before any program runs:

```json
{
  "schema_version": 1,
  "namespace": "config.panel",
  "owner": "org.theos.panel",
  "custom": false,
  "keys": {
    "height": {"type": "int", "default": 32, "min": 16, "max": 128},
    "position": {"type": "enum", "values": ["top", "bottom"], "default": "top"},
    "enabled": {"type": "bool", "default": true}
  }
}
```

A schema with `custom: true` accepts undeclared keys, bounded by custom-key
limits. Declared keys are still validated. A namespace without a valid schema
is dormant: its stored values are preserved but not served or written through
the API.

### Daemon overrides

`overrides.json` contains a flat map of dotted paths. It is written only by
the daemon and should not be hand-edited. External edits are unsupported; the
daemon copies a foreign file to `overrides.json.external` before replacing it.

## Namespaces and paths

- A namespace is `config.<name>`, `extensions.<ext_id>`, or `meta`.
- A path is dotted, for example `config.panel.height`.
- Each segment matches `[a-z][a-z0-9_]*`, and the whole path is at most 256
  bytes.
- `meta.*` is read-only metadata.
- Arrays are atomic values; there are no index paths.

## D-Bus surface

| Interface | Purpose |
| --- | --- |
| `org.theos.Session1.Manager` | Snapshots, reads, schemas, and layer provenance |
| `org.theos.Session1.Config` | `Set`, `SetMany`, `Reset`, `Reload`, and `Flush` |
| `org.theos.Session1.Registry` | `Register` and `Unregister` |

The service object is `/org/theos/Session1/Manager`. Signals are
`ConfigChanged`, `Persisted`, `ConfigReloaded`, and `ConfigReloadFailed`.
Subscriptions are D-Bus match rules; there is no `Subscribe` method and no
retained history.

`theosctl` covers the most common operations. `GetLayers` is also exposed by
`SessionClient`; `SetMany`, `Register`, and `Unregister` are available through
the D-Bus API but have no `theosctl` subcommand or dedicated `SessionClient`
helper.

## Phase 5 synchronization

Applications that need a continuously correct view should use
`SessionSync`, not a plain signal listener plus periodic reads. It installs
match rules before requesting the initial snapshot, buffers early events,
checks `from_revision → to_revision` chains, and recovers from gaps, daemon
instance changes, and disconnects with a fresh snapshot or reconnection. It
does not poll.

Basic flow:

1. Create a session with `SessionSync::connect(namespaces)` or split
   subscription and initialization with `subscribe` plus `initialize`.
2. Inspect `state()` for the current snapshot.
3. Await `next()` for observable synchronization events.
4. For private-bus clients, call `set_bus_address` so reconnection does not
   depend on process-wide environment variables.

Simple operational consumers can use `theosctl watch --json` instead, but must
recover missed events with `theosctl get` or `status` after a restart.

## Persistence timing

- Normal writes use a 350 ms trailing debounce.
- A continuously changing layer cannot stay unpersisted longer than 5 s.
- `Flush` and `--wait-durable` bypass the debounce and coalesce with pending
  work.
- Identical serialized bytes are not rewritten, and there are no idle writes.
- Writes are atomic (`0600`, file `fsync`, rename, directory `fsync`).
- Persistence failures do not roll back applied mutations. They are retried
  with bounded exponential backoff and reported through `meta.persistence`
  and `Persisted` events.

## Hot reload

The watcher observes the configuration directory and reacts only to
`config.yaml`, so editor atomic renames work. A 250 ms trailing debounce
coalesces rapid saves, with a 5 s absolute maximum. A successful reload emits
`ConfigReloaded` only when effective state or shadowed paths change; an
explicit `Reload()` call always reports completion. Invalid YAML leaves the
active configuration untouched. A deleted file becomes an empty user layer.

Watcher failure emits `ConfigReloadFailed`, retries every 250 ms, and performs
a reconciling reload when the watch returns.

## Troubleshooting

| Symptom | Likely cause and action |
| --- | --- |
| `SERVICE_UNAVAILABLE` | The service is not running on the bus address in `DBUS_SESSION_BUS_ADDRESS`, or startup failed before the name was acquired. |
| `UNKNOWN_KEY` | The path is not declared and the namespace is not `custom: true`, or the namespace is dormant. Check `theosctl schema show <namespace>` and `status`. |
| `READ_ONLY_KEY` | The path is under `meta.*`. Metadata is observable only. |
| `INVALID_VALUE` | The value violates the schema type or a bound, or the path or value exceeds a size limit. |
| `REVISION_CONFLICT` | `--expected-revision` no longer matches the namespace revision. Read the current revision and retry if the change is still intended. |
| Value does not change after editing YAML | A daemon override shadows it. Use `theosctl reset <path>`. |
| Effective value is missing after adding YAML | The schema write was invalid or absent, so the namespace is dormant and the data is hidden. Fix the schema and register it again. |
| `durable=false` | The mutation is applied but not yet on disk. Use `theosctl config flush` or wait for a `Persisted` signal. |
| `ConfigReloadFailed` | The YAML was invalid or the watcher failed. The previous active configuration remains in effect. Correct the file or let the watcher recover. |
| `watch` produced no old events | The CLI has no retained history. Install it before changes and use `get`/`status` to recover missed state. |

## Documentation map

- [`cli.md`](cli.md) — full `theosctl` manual.
- [`use-cases.md`](use-cases.md) — supported workflows and which interface to
  use.
- [`limitations.md`](limitations.md) — concerns, gaps, and non-goals.
- [`performance.md`](performance.md) — recorded measurements and the snapshot
  optimization.
- [`architecture.md`](architecture.md) — authoritative behavior specification.
- [`technical-report.md`](technical-report.md) — research and implementation
  plan.
