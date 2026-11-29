# Concerns, limitations, and non-goals

This page records what the current implementation does not do, where its
guarantees stop, and which risks matter to operators and client authors. The
authoritative behavior remains [`architecture.md`](architecture.md); this page
describes implemented scope as of 2026-11-28.

## What the program is

`theos-sessiond` is an in-process configuration engine plus a D-Bus adapter and
a thin CLI. It is the canonical authority for effective configuration. It
validates schemas, merges layers, applies mutations, tracks revisions and
durability, exposes signals, and writes only daemon-owned files.

## What the program is not

- A standalone daemon executable, D-Bus activation file, systemd user unit, and
  per-user installer are provided. There is no system-wide package or default
  schema set. Embedding applications can still create their own connection and
  call `serve`, `serve_on`, or `SessionDaemon::start`.
- It is not a `config.yaml` editor. The daemon never writes the user's YAML.
- It is not an application launcher. It stores intent such as `enabled`; the
  application or session decides what to do with it.
- It is not a general database, event journal, shared-memory bus, or custom
  network protocol.
- It is not a hostile-user security boundary. The session bus is a boundary
  between users, not between programs of the same user. A same-UID process can
  already read and modify that user's files. The service protects against
  buggy or runaway clients, **not hostile** clients of the same user.
- It is not a desktop-environment dependency. Tests use private buses and
  temporary directories.

## Implemented scope gaps

| Area | Current state |
| --- | --- |
| Daemon packaging | Standalone executable, D-Bus activation file, systemd user unit, and per-user installer; no system-wide package or default schemas. |
| Per-client limits | `per-client token-bucket rate limiting` is not implemented. The service uses a global bounded command queue, payload caps, collection caps, and bus quotas. |
| Runtime state | `state.*` namespaces and runtime providers are deferred by the architecture. |
| CLI command set | No `SetMany`, `GetLayers`, `Register`, `Unregister`, `schema validate`, `schema prune`, or `config init` subcommands. These require the D-Bus API or Rust library. |
| Direct QML client | No generic Quickshell/QML D-Bus client is delivered. The top bar uses `busctl --json=short GetSnapshot` plus `theosctl watch --json` to follow the documented snapshot/watch workflow. |
| Diagnostics service | `status` reads metadata, but there is no separate diagnostics command or historical event store. |
| Custom-key authorization | Writes are restricted by schema and path, not by a per-key allowlist. A `custom: true` namespace accepts any same-bus client that can pass bounds. |
| Protocol evolution | Version `1` only. There is no parallel `org.theos.Session2` compatibility layer. |

## Process lifecycle

The standalone daemon requests `org.theos.Session1` with `DO_NOT_QUEUE` and no
replacement flags. A second daemon fails with exit code `3` instead of
replacing a healthy owner. This is deliberate: only one process may be the
canonical authority at a time. A deployment that wants automatic restart must
do it through its service manager after the old process has exited.

D-Bus activation uses that name ownership as its gate. The bus starts the
configured `Exec` command only while the name has no owner. If startup fails,
the caller receives a D-Bus activation error and no name is published. If
another process acquires the name during startup, the activated daemon reports
name acquisition failure with exit code `3`; the shipped systemd unit suppresses
a restart in that case. After an orderly exit, the next client request can
activate a fresh process. Durable configuration survives, but the instance ID
changes, so clients must resynchronize from a snapshot.

`SIGTERM` and `SIGINT` trigger an orderly stop with a final persistence flush
and exit code `0`. Other startup or service failures exit with code `1`, and
usage errors exit with code `2`. A process killed with `SIGKILL`, or a machine
failure, cannot perform that flush; applied-but-not-durable revisions may be
lost, which is the durability model described below.

## Semantic concerns

### Applied is not durable

A mutation is acknowledged after it is applied in memory, revisioned, and
broadcast. `durable: false` is normal. Use `--wait-durable`, `Flush`, or the
`Persisted` signal when the caller needs disk confirmation.

If persistence fails:

- the applied mutation is not rolled back;
- the reply does not claim durability;
- the failure is retried with backoff from 1 s up to 60 s;
- `meta.persistence` reports `failing` while retrying;
- a newer-version file can put persistence into `disabled`, leaving that file
  untouched.

Scripts must not treat a successful `Set` as a successful durable write.

### Reload is transactional, but edits are hints

Directory notifications are hints. The daemon rereads and validates the whole
file, then commits only when the effective result changes. Invalid YAML leaves
active state unchanged and emits `ConfigReloadFailed`. A deleted file means an
empty user layer.

An explicit `Reload()` always reports completion; a notification-driven reload
reports only observable changes. Rapid saves are debounced by 250 ms, bounded
by a 5 s maximum. Watcher failures retry every 250 ms.

### Shadowing can be confusing

Overrides win over the user's YAML. Editing a shadowed YAML key does not change
the effective value. Use `GetLayers` through the D-Bus API to see provenance,
or `theosctl reset <path>` to remove the override.

### Dormant namespaces hide values

Namespaces without a valid schema are reported in `meta.namespaces`, but their
stored values are not served and cannot be written through the API. This is
intentional: unvalidated data must not become effective configuration. Values
are preserved until a valid schema is registered.

### No event history

Signals are live D-Bus broadcasts. There are no daemon-side per-client queues
or retained events. A client that starts late or disconnects must recover from
a snapshot. `theosctl watch` has no history and should not be the only state
source for a long-lived client. Use `SessionSync` when ordering matters.

Slow clients are handled by the bus. A client that exceeds its bus output
quota may be disconnected; revision chains let it detect the gap and
resynchronize.

### Instance IDs change

Each daemon lifetime has a new instance ID. Clients comparing cached state
must discard events from other instances and take a fresh snapshot after a
restart.

## Resource limits

These are implementation bounds from `src/limits.rs` and the D-Bus adapter.
They are starting points, not protocol constants.

| Resource | Bound |
| --- | --- |
| Dotted path length | 256 bytes |
| User YAML file | 1 MiB, depth 32 |
| YAML parser budget | 32,768 nodes, 65,536 events, 64 KiB scalar |
| Request payload | 64 KiB |
| Snapshot payload | 1 MiB |
| D-Bus collection items | 4,096 before schema constraints |
| Custom value | 16 KiB, depth 8 |
| Custom keys per namespace | 256 |
| Overrides file | 256 KiB |
| Schema file | 64 KiB |
| Registered namespaces | 128 |
| Pending worker commands | 128; excess receives `RATE_LIMITED` |
| Presence events queued | 64 |
| Sync match stream queue | 16 messages |
| Sync buffered events during initialization | 64 |
| Sync resynchronization attempts | 3 per event |
| Sync reconnection attempts | 3 |

Persistence timing: 350 ms debounce, 5 s maximum delay, 1 s to 60 s retry
backoff. Hot reload: 250 ms debounce, 5 s maximum delay, 250 ms watcher retry.

## Performance measurement caveats

`docs/performance.md` records real measurements, but they have limits:

- They are **debug-build**, in-process measurements against a private bus, not
  release-build benchmarks.
- Startup timing includes starting `dbus-daemon`, so it is not a pure daemon
  startup measurement.
- The test assertions are gross-regression guardrails, not performance
  guarantees.
- Idle CPU and RSS were measured on one machine over a short window.
- The snapshot cache trades a bounded second wire representation for lower
  repeated-snapshot latency.

Do not treat those numbers as service-level objectives for every machine or
storage device.

## Platform and dependency concerns

- Hot reload requires Linux inotify. Other platforms cannot use the watcher.
- Rust 1.89 or newer is required by the pinned YAML parser.
- zbus is pinned to 6.5.0 with only `default-rt`, `proxy`, and `service`
  features. There is no Tokio dependency.
- Regex patterns are evaluated with a linear-time engine, but pathological or
  numerous user-provided patterns can still affect validation cost.
- `dbus-daemon` is required for D-Bus integration tests.

## Compatibility policy

Public error names, D-Bus signatures, layer order, mutation semantics, and
revision behavior are part of the version `1` contract. Additive changes should
be ignored by old clients. Removals or semantic changes require a new major
interface with a transition plan. No such change is present today.

## Documentation status

For current usage, see [`user-guide.md`](user-guide.md),
[`cli.md`](cli.md), and [`use-cases.md`](use-cases.md). Measurement details are
in [`performance.md`](performance.md). Research decisions and the original
implementation plan are in [`technical-report.md`](technical-report.md).
