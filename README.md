# theOS Session Manager (`theos-sessiond`)

This crate is the configuration engine, persistence layer, and D-Bus service
for theOS Session Manager. It is the canonical authority for effective session
configuration: schemas supply defaults, the user's YAML file supplies personal
values, and daemon-owned JSON overrides supply runtime mutations.

Phase 3 D-Bus API is implemented as a thin façade over that engine, and both
`theosctl` and the standalone `theos-sessiond` daemon use that public API. The
authoritative behavioral specification is
[`docs/architecture.md`](docs/architecture.md);
[`docs/technical-report.md`](docs/technical-report.md) is the research artifact.

It is a configuration authority and service process, not an application
launcher, database, or general-purpose IPC framework. See
[`docs/limitations.md`](docs/limitations.md) for the exact boundary.

## Documentation

- [`docs/dbus-daemon-guide.md`](docs/dbus-daemon-guide.md) — one practical
  reference for the D-Bus API, daemon lifecycle, user commands, testing, and
  application integration.
- [`docs/user-guide.md`](docs/user-guide.md) — build, embed, configure, operate,
  and troubleshoot the service.
- [`docs/cli.md`](docs/cli.md) — complete `theosctl` command manual.
- [`docs/use-cases.md`](docs/use-cases.md) — supported workflows and the
  interface appropriate for each one.
- [`docs/limitations.md`](docs/limitations.md) — concerns, gaps, limits, and
  non-goals.
- [`docs/performance.md`](docs/performance.md) — measured costs and the
  snapshot optimization.
- [`docs/architecture.md`](docs/architecture.md) — authoritative behavioral
  specification.
- [`docs/technical-report.md`](docs/technical-report.md) — research and
  implementation plan.

## Implemented

- Validated configuration paths, namespaces, and native `Value` types.
- Strict JSON schema files, defaults, constraints, custom keys, renames, and
  ownership rules.
- Layer merging (`defaults < user < overrides`), shadowing, and dormant
  namespaces.
- Atomic mutations (`Set`, `SetMany`, `Reset`), no-op detection, global
  revisions, per-namespace revision chains, and instance IDs.
- Strict YAML 1.2 core loading with bounded input, no anchors or aliases, no
  custom tags, and duplicate-key rejection.
- Deterministic JSON serialization for overrides and schema files.
- Atomic file replacement (`0600`, `fsync`, directory `fsync`), stale temp
  cleanup, corrupt-file quarantine, and protection for newer-version overrides.
- Debounced, coalesced writes with a five-second maximum wait, unchanged-byte
  skipping, immediate `Flush`, exponential retry backoff, and durable revision
  tracking.
- D-Bus service on `org.theos.Session1` at `/org/theos/Session1/Manager`, with
  native D-Bus values, bounded payloads, stable error codes, and ordered
  `ConfigChanged`, `Persisted`, `ConfigReloaded`, and `ConfigReloadFailed`
  signals.
- Thin IPC handlers that decode arguments, enqueue bounded commands, and
  translate replies. A worker thread owns the `ConfigStore` and emits signals;
  interface methods perform no filesystem work.
- A `theosctl` client that reads, mutates, resets, reloads, flushes, reports
  status, and watches signals through the public D-Bus API, with text and JSON
  output and stable exit codes.
- Phase 5 synchronization is implemented as a reusable `SessionSync` client:
  match rules are installed before the initial snapshot, early signals are
  buffered, namespace revision chains are validated, and gaps, instance
  changes, and disconnects trigger fresh snapshots or reconnection without
  polling.
- Phase 6 schema registry lifecycle is implemented: ownership is bound to the
  persisted schema, registration is verified against the bus sender, identical
  re-registration is a no-op, newer schemas migrate renames and defaults in
  one revision, and active, inactive and dormant namespaces are reported in
  `meta.namespaces`.
- Phase 7 hot reload is implemented: a Linux inotify watcher observes the
  configuration directory, trailing debounce coalesces rapid edits, and every
  notification feeds the same staged transactional reload used by `Reload()`.
  Invalid edits leave active state untouched, deleted files become an empty
  user layer, and watcher failures are reported, retried, and reconciled.
- Phase 8 hardening and performance is implemented: failure and resource-limit
  tests cover malformed input, persistence failure, queue overflow, and
  oversized filters. Repeated snapshots are assembled from cached per-namespace
  wire fragments, and a repeatable private-bus test records idle CPU, memory,
  startup, snapshot, mutation, and persistence measurements. See
  [`docs/performance.md`](docs/performance.md).
- A standalone daemon executable named `theos-sessiond` initializes the store,
  exposes the D-Bus API, owns `org.theos.Session1`, rejects a duplicate owner,
  and performs an orderly stop with a final flush on `SIGTERM` or `SIGINT`.
  Real-process tests launch the binary independently of `theosctl`.
- Session-bus activation through an installed D-Bus service file and a
  `Type=dbus` systemd user service. The first client request starts the daemon;
  a second daemon cannot replace the existing owner, and a later request can
  activate it again after an orderly exit.

### Synchronization limits

`SessionSync` uses fixed bounds from `src/limits.rs`: 16 queued signals per
match stream, 64 buffered events during initialization, at most 3 consecutive
resynchronization attempts and at most 3 reconnection attempts. An overflow is
treated as a gap and recovered with a fresh snapshot. A synchronizing client
needs a bus address that can be reconnected after the daemon restarts; the
library exposes `set_bus_address` for private-bus and testing use.

### Hot reload behavior

The watcher monitors the directory containing `config.yaml`, not only the file,
so an editor can atomically rename a temporary file over it. It reacts only to
the `config.yaml` name; daemon-owned files in the state directory never create
a self-write loop, even if both directories are configured to the same path.
Relevant events are hints: the store rereads the complete file, validates a
candidate state, and commits only when the effective result changes.

A trailing debounce of 250 ms coalesces rapid saves, with a five-second
absolute maximum so a continuous writer cannot postpone reload forever. A
successful notification-driven reload emits `ConfigReloaded` only when the
effective state or shadowed paths change. An explicit `Reload()` call always
emits `ConfigReloaded`, matching the public method's completion semantics.
Invalid YAML emits `ConfigReloadFailed` with code `RELOAD_FAILED` and leaves
the previous configuration and revision active.

If the watched directory disappears or inotify reports an overflow, the daemon
emits one `ConfigReloadFailed`, retries every 250 ms, and performs a
reconciling reload when the watch is re-established. Watcher notifications use
the same bounded command queue as client requests, so a slow worker applies
backpressure instead of growing an unbounded event queue.

### Snapshot cache and measurements

`GetSnapshot` caches wire-form fragments for registered namespaces. A value
change invalidates only the namespaces named in its `ConfigChanged` events;
reloads and structural changes clear the cache. Unknown namespace filters never
enter the cache, and the assembled snapshot still obeys the 1 MiB payload limit.

`tests/performance_integration.rs` measures the in-process service over a
private bus in a debug build. It prints recorded values for startup, snapshot
latency, mutation latency, durable-write overhead, idle CPU, process RSS, and
idle disk writes. Baseline and optimized results are recorded in
[`docs/performance.md`](docs/performance.md).

## Not yet implemented

- A system-wide distribution package. The provided installer places binaries,
  the D-Bus activation file, the systemd user unit, and the shipped
  `config.quickshell_topbar` schema under a chosen prefix. Other applications
  still supply their own schemas.
- Per-client limits and token-bucket rate limiting. The service currently
  enforces a global bounded command queue and payload size limits.
- Runtime `state.*` namespaces, which are deferred by the architecture.
- `theosctl schema prune`: the architecture mentions it, but §9.2 defines no
  D-Bus method for it, so it is not exposed through a client that would have
  to bypass the daemon's canonical authority.

## Requirements and build

Rust 1.89 or newer is required by `serde-saphyr` 2.2.0. The hot reload watcher
uses Linux inotify through the `libc` crate, so the daemon is Linux-oriented.
No desktop environment is needed. Building the library and CLI needs no system
bus; the D-Bus and CLI integration tests need `dbus-daemon` on `PATH`. A
running session bus is needed when embedding the service in a daemon or using
`theosctl` against it.

```sh
cargo build --manifest-path sessiond/Cargo.toml
cargo test --manifest-path sessiond/Cargo.toml
cargo fmt --manifest-path sessiond/Cargo.toml --all -- --check
cargo clippy --manifest-path sessiond/Cargo.toml --all-targets -- -D warnings
cargo llvm-cov --manifest-path sessiond/Cargo.toml --all-targets --fail-under-lines 90 --summary-only -- --test-threads=1
cargo test --manifest-path sessiond/Cargo.toml --test performance_integration -- --nocapture --test-threads=1
```

Coverage runs with one test thread. The D-Bus integration suite starts a
private bus per test; serial execution keeps those bus lifetimes deterministic
under instrumentation. The performance test also runs serially and prints its
recorded measurements; its assertions are gross-regression guardrails, not a
benchmark of release-build performance.

## Running the standalone daemon

`cargo build --manifest-path sessiond/Cargo.toml` produces both
`target/debug/theos-sessiond` and `target/debug/theosctl`. Launch the daemon on
the session bus with:

```sh
theos-sessiond
```

It resolves paths from `XDG_CONFIG_HOME`, `XDG_STATE_HOME`, and `HOME`, loads
schemas and configuration, starts its worker and watchers, registers the three
interfaces, and then owns `org.theos.Session1`. `--system-schema-dir <DIR>`
overrides the shipped-schema directory for custom installs. `--help` and
`--version` work without a bus.

A second daemon does not replace a healthy owner: it exits with code `3` and
reports that the D-Bus name is already owned. Startup failures exit with code
`1` before the name is acquired; usage errors exit with code `2`. `SIGTERM` and
`SIGINT` stop the watchers, perform a final persistence flush, and exit `0`.
The daemon can therefore be run independently of `theosctl`.

To install the per-user service definition:

```sh
make install-sessiond PREFIX=$HOME/.local
```

This copies both binaries into `$PREFIX/bin`, installs the D-Bus activation
file at `$XDG_DATA_HOME/dbus-1/services/org.theos.Session1.service`, installs a
`Type=dbus` systemd user service at
`$XDG_DATA_HOME/systemd/user/theos-sessiond.service`, and installs the shipped
launcher, topbar, and `config.ui` schemas at
`$XDG_DATA_HOME/theos/schemas.d`. Both service files pass
`--system-schema-dir` so the schemas are available without root. Reload the
session bus and run `systemctl --user daemon-reload` after installation.

With the activation file visible to the session bus, any client request —
including `theosctl get config.panel.height` — starts the daemon on demand.
The bus routes requests to the existing owner instead of launching a second
process. A startup failure is returned to the client and the service name is
never published. After an orderly exit, the next request activates a fresh
process that reloads durable state.

## Files and paths

| Purpose | Path |
| --- | --- |
| User-edited YAML | `$XDG_CONFIG_HOME/theos/config.yaml`, fallback `$HOME/.config/theos/config.yaml` |
| Daemon overrides | `$XDG_STATE_HOME/theos/overrides.json`, fallback `$HOME/.local/state/theos/overrides.json` |
| Registered schemas | `$XDG_STATE_HOME/theos/schemas.d/`, fallback `$HOME/.local/state/theos/schemas.d/` |
| Shipped schemas (default) | `/usr/share/theos/schemas.d/` |
| Shipped schemas (this installer) | `$XDG_DATA_HOME/theos/schemas.d/`, passed via `--system-schema-dir` |

`StorePaths::new` and `StorePaths::with_system_schema_dir` allow tests and
embedding applications to supply explicit directories. The daemon never writes
the user's YAML file.

## Using the library

`ConfigStore` owns an `Engine` and the daemon-owned files. Callers mutate
through `ConfigStore::set`, `set_many`, `reset`, and `register_schema`; they
drive timers with `ConfigStore::tick`, request immediate durability with
`ConfigStore::flush`, and observe `PersistedEvent` values through
`take_persisted_events`. Time is caller-supplied as `Instant` values, so the
whole persistence state machine is testable without sleeping or spawning a
background thread.

A mutation is applied and revisioned before it is durable. Unless
`wait_durable` is set, the result reports `durable: false`; `Flush` or a later
`Persisted` event reports the revision once the bytes are on disk. Failures do
not roll back applied changes.

## D-Bus service

The service owns bus name `org.theos.Session1` and object path
`/org/theos/Session1/Manager`. It registers three interfaces:

| Interface | Methods |
| --- | --- |
| `org.theos.Session1.Manager` | `GetSnapshot(as) → (s,t,a{st},a{sv})`, `Get(s) → (t,v)`, `GetSchema(s) → a{sv}`, `GetLayers(s) → a{sv}` |
| `org.theos.Session1.Config` | `Set(s,v,a{sv}) → (t,b)`, `SetMany(a{sv},a{sv}) → (t,b)`, `Reset(s,a{sv}) → (t,b)`, `Reload() → ()`, `Flush() → t` |
| `org.theos.Session1.Registry` | `Register(s,s,a{sv}) → t`, `Unregister(s) → ()` |

Mutation options are a `a{sv}` map with optional `expected_revision` (`t`) and
`wait_durable` (`b`, default `false`); unknown options are rejected. `SetMany`
is atomic, and a no-op mutation does not create a revision. `meta.*` values are
readable but not writable. `Unregister` changes namespace presence; it does not
delete configuration values.

Clients subscribe with D-Bus match rules; there is no `Subscribe` method.
`ConfigChanged(s,s,t,t,s,a{sv},as)` carries namespace, instance ID, from/to
revisions, origin, changed values, and removed paths. The namespace is the
first argument, so `arg0` match rules can select one namespace. Other signals
are `Persisted(s,t)`, `ConfigReloaded(t,as,as)`, and
`ConfigReloadFailed(s,s)`. Clients should ignore unknown origins.

Errors use stable names under `org.theos.Session1.Error.`, including
`INVALID_CONFIG`, `SCHEMA_VALIDATION_FAILED`, `UNKNOWN_KEY`, `READ_ONLY_KEY`,
`INVALID_VALUE`, `REVISION_CONFLICT`, `PERSISTENCE_FAILED`, `RELOAD_FAILED`,
`RATE_LIMITED`, `UNSUPPORTED_PROTOCOL`, and `NAMESPACE_CONFLICT`. Public error
messages do not include filesystem paths.

The standalone binary uses the same embedding API. To embed the service in
another application, create a D-Bus connection and call
`theos_sessiond::serve(StorePaths)` or `SessionDaemon::start(connection, paths)`
followed by `run()`. The bus name is acquired only after the store is loaded,
the worker is running, and all interfaces are registered. Shut down with
`SessionDaemon::shutdown()` so the final flush completes and both helper
threads stop. The installed D-Bus activation file starts the standalone binary
for clients that do not embed the service themselves.

## Schema lifecycle

`Register` requires the caller to own the well-known bus name matching its
`program_id`. Ownership is stored in the namespace's schema file, so a restart
or program disappearance does not release it. Disappearance changes the
status from `active` to `inactive` without changing values; registration of a
valid schema changes a dormant namespace to `active`. At daemon startup the
presence watcher installs its match rule first; the daemon then queries existing
owners once and applies the result before requesting the service name, so
programs that were already live are not misreported as inactive.

`meta.namespaces` includes dormant namespaces discovered from stored user and
override values. Because a dormant namespace has no valid schema, its wire
entry uses an empty `owner` and `schema_version` 0. Lifecycle-only changes are
announced with a `ConfigChanged` event whose namespace is `meta`, origin is
`system`, and `from_revision` equals `to_revision`; they never advance the
configuration revision. Revision-chain synchronizers therefore treat them as
duplicate metadata, so a consumer that needs current status should re-read
`meta.namespaces` when such an event arrives.

An identical re-registration writes no file and produces no revision; if the
caller is live, it also refreshes a namespace that was inactive. A registration
that upgrades a system-provided schema may add keys, but it may not remove or
retype keys declared by the system file. Renames are allowed only when the old
schema came from a registration.

Registered schemas are written atomically to the state schema directory.
Invalid files leave their namespaces dormant and are never rewritten, and a
schema file with a newer wire version is left untouched with persistence
disabled for that file.

## `theosctl`

`cargo build --manifest-path sessiond/Cargo.toml` produces the `theosctl`
binary. It connects to the session bus (`DBUS_SESSION_BUS_ADDRESS`) and uses only
the public service API; it never reads YAML, schema files, or overrides, and it
does not validate values locally.

```text
theosctl get <path> [--json]
theosctl set <path> <value> [--expected-revision N] [--wait-durable] [--json]
theosctl reset <path> [--expected-revision N] [--wait-durable] [--json]
theosctl schema show <namespace> [--json]
theosctl config reload [--json]
theosctl config flush [--json]
theosctl status [--json]
theosctl watch [namespace] [--json]
theosctl help [command]
theosctl version
```

Examples:

```sh
theosctl get config.panel.height
theosctl set config.panel.height 48
theosctl set config.panel.position string:top
theosctl set config.panel.modes 'json:["left","right"]'
theosctl reset config.panel.height --wait-durable --json
theosctl schema show config.panel
theosctl config reload
theosctl config flush --json
theosctl status --json
theosctl watch config.panel --json
```

Values may use explicit `bool:`, `int:`, `float:`, `string:` or `json:` prefixes
to avoid ambiguity. Bare integers, booleans and JSON containers are inferred;
other bare text is a string. Use `--` before a value that starts with `-`.

Global `--json` emits one JSON object per successful command on stdout and a
JSON error object on stderr. Text mode prints values directly and human-readable
status lines. `--expected-revision` requires the current namespace revision to
match; `--wait-durable` waits for persistence before replying. A mutation reply
reports both `revision` and `durable` so an applied change is never presented as
durable unless persistence confirms it.

Exit codes are `0` for success, `1` for service or operation failures, and `2`
for usage errors (including invalid values and unknown options). Service error
codes such as `UNKNOWN_KEY` and `REVISION_CONFLICT` are preserved in both text
and JSON output. `theosctl --help` and `theosctl help <command>` document each
command.

`watch` installs a D-Bus match rule for `ConfigChanged` and prints one line per
event. An optional namespace adds an exact `arg0` filter. It reports a readiness
line on stderr after the match rule is installed. There is no polling and no
retained history: events missed while the process is stopped must be recovered
with `get`. Watch terminates when the bus connection closes. A running daemon
on the session bus is required for all commands except `help` and `version`.

## Format-version note

The `schema_version` in user YAML and overrides JSON is the supported file
format version; newer values are rejected with `UNSUPPORTED_PROTOCOL`. In
schema files, `schema_version` is the per-namespace migration version from
architecture §6.6, so higher values are valid upgrades and are accepted after
`renames` and compatibility checks. This distinction resolves the tension
between §6.6 and §12.6 of the specification without changing either protocol
semantics or persistence behavior.

## Verification

Task-level acceptance criteria and evidence records live in the repository's
`docs/verification/tasks/` and `docs/evidence/` directories. Run a task with:

```sh
sh scripts/agent/verify.sh task <TASK_ID>
```
