# Theos Session Manager — Technical Report and Implementation Plan

Date: 2026-11-28  
Status: research and planning report. Phase 1 implementation is tracked separately; Phase 2 persistence is tracked separately; Phase 3 D-Bus API is tracked separately. This document remains the research artifact and does not itself describe the engine code.

This report analyses `docs/architecture.md` and produces an implementation plan for `theos-sessiond`. It does not implement the daemon. The authoritative behavioral source remains `docs/architecture.md`; where this report recommends a library, runtime, or tuning choice, it does not change protocol semantics, persistence behavior, ownership rules, configuration layering, revision behavior, or compatibility policy.

For current implementation usage rather than research context, see [`user-guide.md`](user-guide.md), [`cli.md`](cli.md), [`use-cases.md`](use-cases.md), and [`limitations.md`](limitations.md).

Implementation status: Phase 3 added a thin D-Bus façade using the pinned `zbus` 6.5.0 runtime, native `zbus::wire` values, and no Tokio dependency. Asynchronous interface methods decode arguments, enqueue bounded commands, and translate replies; one worker thread owns the `ConfigStore`, performs filesystem work, and emits signals. The `NameOwnerChanged` watcher updates registry presence without deleting values or creating revisions. The service exposes the Manager, Config, and Registry interfaces and the four architecture signals. CLI is implemented as a `theosctl` binary that calls only the public D-Bus API: get/set/reset, schema show, config reload/flush, status, watch via match rules, text and JSON output, stable error codes, and exit codes 0/1/2. Phase 5 synchronization is implemented as a client-side `SessionSync` layer: it installs match rules before `GetSnapshot`, buffers early signals, applies only valid `from_revision → to_revision` chains, and recovers from gaps, daemon instance changes and stream loss with fresh snapshots or reconnection. It uses bounded match queues (16), initialization buffers (64), resynchronization attempts (3) and reconnection attempts (3). It does not read configuration files or introduce polling. Phase 6 schema registry lifecycle is implemented with verified registration and persisted ownership, idempotent re-registration with presence refresh, system-declared key protection, renames and default migration, active/inactive/dormant reporting, custom keys and limits, and atomic schema persistence; startup presence reconciliation and metadata-only `ConfigChanged` events keep lifecycle state observable without revisions. Phase 7 hot reload is implemented with a Linux inotify directory watcher, a 250 ms trailing debounce bounded by a five-second maximum delay, notification-driven transactional reloads, shadow reporting, invalid-reload preservation, and watcher failure reporting, retry, and reconciliation. Phase 8 hardening and performance is implemented with failure and resource-limit tests, bounded snapshot namespace filters, a bounded command queue test, cached per-namespace snapshot fragments, and a repeatable private-bus measurement harness; measured results are recorded in [`performance.md`](performance.md). Phase 9 adds a standalone daemon executable with ordered startup, non-replacing well-known-name acquisition, `SIGTERM`/`SIGINT` shutdown, final flush, and real-process tests. Phase 10 adds a D-Bus service activation definition, a `Type=dbus` systemd user service, an installer that expands the absolute executable path, activation failure handling, duplicate prevention through bus name ownership, and real-process activation and reactivation tests. It does not provide per-client token-bucket rate limiting, `theosctl schema prune` (no §9.2 D-Bus method exists for it), or deferred `state.*` runtime features.

## 1. Executive summary

Rust remains a suitable implementation language. The recommended shape is a small single-process daemon with one event loop that owns configuration state, a separate persistence worker, and a filesystem-watch bridge. Use `zbus` 6.5.0 with its built-in `zruntime` rather than adding Tokio. Use native D-Bus types through `zbus::wire`; do not add a standalone `zvariant` dependency because it is deprecated as of zbus 6.

The configuration engine should be implemented and tested before D-Bus is exposed. The user YAML parser is the highest library risk: `serde-saphyr` 2.2.0 is the primary candidate because it advertises panic-free parsing, budgets, duplicate-key policy, and alias limits, but a Phase 1 spike must verify YAML 1.2 core behavior, anchor/alias rejection, duplicate-key rejection, and strict typing. `yaml-rust2` 0.13.2 is the fallback if Serde integration or policy controls are insufficient. `serde_yaml` is archived and `serde_yml` is deprecated, so neither should be adopted.

Quickshell direct generic D-Bus support is **not confirmed on the installed system**. A local Quickshell 0.3.2 probe found `Qt.dbusCall`, `Qt.dbusConnect`, and `Qt.dbusSignal` to be `undefined`, and installed QML modules expose only specific D-Bus features such as `Quickshell.DBusMenu`, not a generic method/signal client. The MVP should therefore use the architecture's allowed fallback: a centralized singleton client backed by `theosctl watch --json` through Quickshell `Process`/`StdioCollector`. A C++ plugin remains an option if the bridge fails Phase 0 latency or resource gates.

Implementation should follow architecture §20 in stages: Quickshell prototype, pure config engine, persistence, D-Bus/CLI, registration, synchronization, resource protection, hot reload, Quickshell client, and finally measurement-driven optimization. No optimization should be introduced before it has a baseline and a criterion-level measurement.

## 2. Scope, method, and evidence basis

This report is based on:

- A complete reading of `/home/hymb/Documents/theOS/sessiond/docs/architecture.md` (808 lines, 24 numbered sections).
- Local tool inspection: `rustc 1.100.0`, `cargo 1.100.0`, `quickshell 0.3.2`, `qml6` with Qt 6.12.0, `busctl`, `dbus-send`, `dbus-daemon`, and `dbus-broker`.
- A local Quickshell QML probe under `/tmp/opencode/qsprobe/shell.qml`.
- Installed QML module metadata under `/usr/lib/qt6/qml/Quickshell/qmldir`.
- Crate metadata from crates.io and API documentation from docs.rs, queried on 2026-11-28.
- Existing repository verification tooling: `docs/verification/tasks/TASK_SCHEMA.md`, `scripts/agent/verify.sh`, and the criterion-level evidence model.

Explicit non-goals for this report:

- No daemon source code, `Cargo.toml`, `Cargo.lock`, or build output.
- No changes to protocol semantics or architecture decisions.
- No implementation of deferred `state.*` runtime features from §21.
- No claim that unbuilt libraries have measured binary size, RSS, or latency in this project. Resource claims are design expectations that must be verified in Phase 9.

## 3. Architecture analysis

### 3.1 Architecture section map

| Section | Requirement | Implementation consequence |
| --- | --- | --- |
| §1 | Configuration-only MVP; `config.*`, `extensions.*`, read-only `meta`; `state.*` deferred. | Keep the first release focused on configuration; reserve `state.*` but do not implement runtime providers. |
| §2 | Fourteen principles, including canonical authority, layering, native D-Bus types, transactional reload, revisions, no polling, bounded resources. | Treat principles as invariants and encode them in module boundaries and tests. |
| §3 | Four subsystems: schema registry, config engine, persistence, client limits. | Use these as the top-level daemon boundaries; subscriptions remain bus match rules. |
| §4 | `Type=dbus` systemd user service and D-Bus activation; acquire the name only after state is ready. | Initialize config state before requesting `org.theos.Session1`; clients can trust visible readiness. |
| §5 | Layers, namespaces, dotted paths, native D-Bus value types, read-only `meta`. | Model paths and values explicitly; do not serialize IPC payloads as JSON strings. |
| §6 | Stable `program_id`, registration, persisted ownership, JSON schemas, custom keys, active/inactive/dormant status. | Ownership must live in schema files, not in process lifetime; validate registration against the bus sender. |
| §7 | User YAML and daemon-written JSON overrides; strict YAML 1.2 core, no anchors/aliases/duplicate keys. | Parser policy is a hard requirement; the daemon must never create or edit `config.yaml`. |
| §8 | Deterministic load/merge pipeline; incomplete or invalid files never become active. | Build a candidate snapshot and commit only after full validation. |
| §9 | `org.theos.Session1`, three interfaces, methods, signals, match-rule subscriptions, stable errors. | Generate service definitions with zbus; keep signatures exactly as specified. |
| §10 | Global revision plus per-namespace `from`/`to` chains, instance ID, snapshot recovery. | Revision tracking must be part of the config engine, not client-specific state. |
| §11 | Validated atomic mutations; no-op mutations do not revise; apply and broadcast before persistence. | Implement one mutation pipeline used by `Set`, `SetMany`, and `Reset`. |
| §12 | Atomic file replacement, `fsync`, applied versus durable revision, retry semantics. | Use an off-loop persistence worker with at most one operation in flight. |
| §13 | Debounce 250–500 ms, maximum wait 5 s, no idle writes, no write for unchanged bytes. | Keep only latest values per path and compare serialized bytes before writing. |
| §14 | Directory watcher, debounced transactional reload, shadowing, foreign override handling, watcher recovery. | Treat filesystem events as hints; content comparison and candidate validation are authoritative. |
| §15 | Open reads, schema-validated writes, initial limits, token buckets, bus-owned backpressure. | Do not keep per-client queues; rely on bus match rules and detect gaps via revisions. |
| §16 | Fixed startup order and recovery behavior; new instance ID after restart. | Startup must produce a complete snapshot before the service name is acquired. |
| §17 | Performance targets are goals to measure: idle CPU, snapshot latency, signal latency, no idle writes. | Define measurement harnesses before optimization; record actual values. |
| §18 | Quickshell singleton client; feasibility risk for QML D-Bus and `a{sv}`. | Prototype Phase 0; use bridge or plugin if direct QML D-Bus is unavailable. |
| §19 | Functional, schema/ownership, reload, persistence, and resource tests. | Build deterministic integration tests with private buses and temporary XDG directories. |
| §20 | Ten phases from Quickshell prototype to diagnostics and optimization. | Use phases as implementation gates; do not skip ahead to client polish. |
| §21 | `state.*`, runtime batching, events, derived state, journal, database, custom IPC are deferred. | Keep extension hooks but reject scope creep. |
| §22 | Seven open questions about Quickshell, write permissions, compatibility, transfer, migration, custom keys, tuning. | Resolve decisions explicitly before the phases they affect. |
| §23 | Final decisions such as Rust, D-Bus, layers, ownership, revisions, durability semantics. | Treat this table as settled unless a proposal changes the architecture. |
| §24 | Single authority, silent when unchanged, snapshot-based recovery, bounded resources. | Use as the final acceptance principle for code review. |

### 3.2 Invariants and enforcement points

| Invariant | Enforcement point | Required verification |
| --- | --- | --- |
| The daemon is the canonical authority; clients do not parse configuration files. | D-Bus façade is the only client-facing configuration API; no file paths are exposed in methods. | Integration tests use clients that have no access to fixture files. |
| The daemon never writes the user-edited YAML. | Persistence module is restricted to state/schema paths; config watcher is read-only. | Test that YAML mtime, inode, and bytes are unchanged after mutations and reloads. |
| Invalid reloads never replace the active configuration. | Config engine builds a candidate snapshot and commits only after full validation. | Truncated YAML, invalid values, duplicate keys, and wrong types leave active state unchanged and emit `ConfigReloadFailed`. |
| `SetMany` is atomic. | Mutation pipeline validates every entry before building a candidate; one commit follows. | Mixed valid/invalid batch applies nothing and creates no revision. |
| No-op mutations do not create revisions. | Effective-value diff occurs before revision increment and broadcast. | Setting a value equal to the lower effective layer returns current revision with no signal. |
| Namespace ownership persists when a program disappears. | Registry changes status to `inactive` and leaves schema owner and config untouched. | `NameOwnerChanged` with empty new owner does not alter values or owner. |
| Program disappearance does not delete configuration. | Registry and persistence never couple lifecycle to owner presence. | Restart daemon with owner absent; values remain readable. |
| Dormant namespaces do not expose unvalidated data. | Schema registry filters namespaces without a valid schema from snapshots, `Get`, and events. | Stored values for a missing schema remain on disk but are absent from `GetSnapshot`. |
| Revision chains detect missed changes. | Revision tracker emits `from_revision` and `to_revision` per namespace. | Simulate a dropped signal and require resynchronization on `from_revision` mismatch. |
| Daemon instance IDs distinguish lifetimes. | Instance ID is generated at startup and included in snapshots and signals. | Client resynchronizes after a daemon restart. |
| Clients recover through snapshots rather than polling. | Match rules are installed before `GetSnapshot`; buffered events are deduplicated by revision and instance ID. | Snapshot/subscribe race test with injected events. |
| Persistence never falsely reports data as durable. | `durable_revision` advances only after file `fsync`, directory `fsync`, and successful rename. | Inject failure before each durability step and verify `durable=false` or `PERSISTENCE_FAILED`. |
| Persistence snapshots cannot regress to an older revision. | Single in-flight writer captures revision and serialized bytes; mutations during write re-arm dirty state. | Flood mutations during a slow write; durable revision remains monotonic. |
| Mutations are validated before committing. | Schema validation occurs before candidate construction for every mutation. | Unknown keys, read-only keys, invalid values, and constraint violations are rejected with stable errors. |
| Resource limits are enforced. | Limits module applies payload caps, token buckets, and schema/value bounds at IPC boundaries. | Oversized requests and floods receive `RATE_LIMITED` or `INVALID_VALUE` without global exhaustion. |
| Slow clients cannot exhaust daemon resources. | The bus owns delivery queues; the daemon keeps no per-client event history. | A stalled subscriber is disconnected by bus quota while other clients continue. |
| D-Bus operations never perform blocking filesystem work in the event loop. | Disk reads/writes and watcher reconciliation run through a worker/channel boundary. | Inject slow `fsync`; `ConfigChanged` latency remains within target. |
| Payloads use native D-Bus types. | zbus method signatures and value variants map directly to `a{sv}`, `av`, `x`, `d`, `s`, `b`, and `t`. | Introspection and wire-signature tests assert exact signatures. |

### 3.3 Event flows

**Startup.** Generate instance ID, load system schemas then state schemas, build defaults, load overrides, parse and validate the complete user YAML, merge layers, produce the effective snapshot, establish the watcher, then acquire the bus name. A client that can resolve the name never sees partially initialized state.

**Mutation.** Apply limits, verify path and writability, validate the value against the schema, compare `expected_revision`, build a candidate, diff, and reject no-ops. On change, update overrides and effective state, increment the global revision, emit one signal per affected namespace, mark persistence dirty, and reply with `durable=false` unless `wait_durable` was requested. Persistence happens off-loop and reports durability separately.

**Hot reload.** A directory watcher event is a hint. The daemon debounces, reads the entire file, validates it, recomputes defaults plus candidate user layer plus current overrides, diffs against active state, and commits only if valid and different. Failures leave active state unchanged. Overrides are not hot-reloaded; external edits to them are detected by byte comparison before replacement.

**Client synchronization.** A client installs bus match rules first, buffers events, calls `GetSnapshot`, installs the snapshot with per-namespace revisions, discards events at or below the snapshot revision or from a different instance, and then applies only chain-continuous events. Any mismatch triggers a fresh snapshot. There are no polling loops and no daemon-side per-client queues.

## 4. Rust and D-Bus ecosystem assessment

### 4.1 Async runtime

zbus 6.5.0's default runtime is `zruntime`, not Tokio. The daemon can therefore avoid adding Tokio and its thread pool. Recommended model:

- One zruntime-driven task owns the effective configuration and handles D-Bus methods and signals.
- One persistence worker receives already-serialized snapshots and performs file, `fsync`, rename, retry, and directory-sync work.
- The filesystem watcher runs on a blocking thread or small adapter and sends events through a bounded channel.
- Shared mutable state is limited to command channels and a small durability status; no locks protect the effective configuration because one task owns it.

This model matches the workload: IPC is event-driven, disk work is infrequent and coalesced, and idle CPU should be near zero. Tokio should only be introduced if a measured zruntime limitation appears; it would add transitive dependencies, runtime initialization, and a multi-threaded scheduler that this service does not need.

### 4.2 zbus suitability

zbus 6.5.0 was released 2026-11-20, requires Rust 1.89, and is actively maintained. Its feature set in 6.5.0 includes `default-rt`, `proxy`, `service`, `object-manager`, and `tracing` by default; `tokio` is opt-in. The daemon should keep `default-features = false` and enable only `default-rt`, `proxy`, and `service` initially. `tracing` can be added when diagnostics work begins if its runtime cost is acceptable; it is not required for protocol correctness.

Relevant capabilities:

- The `service` feature supports defining the three interfaces and emitting typed signals.
- The `proxy` feature supports `theosctl` and client tests.
- `zbus::fdo::DBusProxy::add_match_rule` supports the subscription model without a custom `Subscribe` method.
- `zbus::wire` provides native D-Bus value encoding; the standalone `zvariant` crate is deprecated and should not be a direct dependency.
- `GetNameOwner` can verify that a registering sender owns its claimed `program_id` bus name.

zbus 6 renamed several wire APIs compared with earlier releases, so the implementation should pin a known version and read the 6.x upgrade guide before coding. This is a maintenance risk, not a reason to hand-roll wire encoding.

### 4.3 Native value mapping

The architecture's value types map cleanly to zbus/zvariant types:

| Configuration value | D-Bus type | Rust-side treatment |
| --- | --- | --- |
| object | `a{sv}` | Bounded map of string path to native variant; nested snapshots use nested `a{sv}`. |
| array | `av` | Atomic value; validate item type and `max_items`. |
| string | `s` | Validate length/pattern; reject interior NUL at the boundary. |
| bool | `b` | Strict boolean only. |
| integer | `x` | Schema chooses signed 64-bit. |
| float | `d` | Accept `x` where schema expects float, never the reverse. |
| null | absent key | Represent as removal or absent optional entry, not a D-Bus null variant. |

Every inbound variant must be size- and depth-checked before conversion into the internal value model. This prevents oversized or deeply nested D-Bus messages from producing unbounded allocations.

### 4.4 Filesystem watching

`notify` 9.0.0 provides event-driven directory watching and `Event::need_rescan`, which supports the architecture's requirement to reconcile after missed events. It requires Rust 1.91, which is satisfied by the local 1.100 toolchain. Its default dependencies include `libc`, `log`, `notify-types`, `inotify`, `mio`, and `walkdir`; this is acceptable for a service that must watch one directory.

`inotify` 0.11.5 is smaller and Linux-specific. It is a viable fallback if `notify` startup or transitive size becomes a measured problem, but it lacks cross-backend abstractions and explicit rescan signaling. Polling is rejected.

### 4.5 YAML and JSON handling

YAML is the highest library-risk area because the architecture requires all of the following:

- YAML 1.2 core schema, where `yes`, `no`, `on`, and `off` are strings.
- No custom tags.
- Anchors and aliases rejected.
- Duplicate keys rejected.
- Strict typing with no coercion from strings.
- File size limit 1 MiB and nesting depth 32.
- Panic-free handling of malformed external input.

`serde-saphyr` 2.2.0 advertises panic-free parsing, duplicate-key policy, alias limits, and budgets. It is the primary candidate, but a Phase 1 spike must prove that its defaults can enforce the exact policy above. `yaml-rust2` 0.13.2 is fully YAML 1.2 compliant and is the fallback if the Serde-based candidate cannot reject aliases or express the required budgets. `serde_yaml` is archived and `serde_yml` is deprecated; adopting either would conflict with the architecture's maintenance requirement.

For daemon-written files, `serde` 1.0.229 and `serde_json` 1.0.154 are sufficient. Deterministic output is achieved by using ordered map keys and a stable schema for overrides and schema files. No JSON string layer is used for D-Bus payloads.

## 5. Quickshell D-Bus integration feasibility

### 5.1 Evidence

Local evidence collected on 2026-11-28:

```text
$ quickshell --version
Quickshell 0.3.2 (revision , distributed by Arch Linux)

$ grep -R -n -i 'dbus' /usr/lib/qt6/qml/Quickshell/qmldir /usr/lib/qt6/qml/Quickshell/*/qmldir
/usr/lib/qt6/qml/Quickshell/DBusMenu/qmldir:1:module Quickshell.DBusMenu
...
```

A minimal QML probe under `/tmp/opencode/qsprobe/shell.qml` logged:

```text
PROBE-BEGIN
PROBE-Qt.dbusCall=undefined
PROBE-Qt.dbusConnect=undefined
PROBE-Qt.dbusSignal=undefined
PROBE-END
Configuration Loaded
```

The Quickshell 0.3.0 official documentation available online documents `Process`, `StdioCollector`, and `Quickshell.Io`, but does not confirm a generic D-Bus method/signal API. A third-party Quickshell Book page claims `Qt.dbusCall()` and `Qt.dbusConnect()` exist, but the local probe disproves that claim for the installed environment. Installed modules include D-Bus-specific features such as `Quickshell.DBusMenu`, MPRIS, SystemTray, and Bluetooth, but no general-purpose D-Bus client module was found.

### 5.2 Decision

Do not design the MVP around direct QML D-Bus access. The installed environment does not provide the required generic method/signal API, and relying on an unverified third-party claim would violate the repository's evidence-over-confidence rule.

Recommended Phase 0 path:

1. Use Quickshell `Process` and `StdioCollector` to run `theosctl watch --json`.
2. Let `theosctl` perform all D-Bus match-rule setup, snapshot synchronization, and signal handling.
3. Parse the JSON line stream into a single reactive Quickshell singleton cache.
4. Verify one method call and one signal round-trip, including an `a{sv}` value.

Keep the singleton client behind a narrow internal interface so a later C++ plugin can replace the transport without changing QML components. Evaluate a C++ Qt DBus plugin only if the bridge fails Phase 0 gates for startup time, event latency, or resource use. The third-party `dbusqml` project is not validated locally and should not be adopted without its own spike.

This resolves the architecture §18 risk for the current environment: direct QML D-Bus is unavailable, and the bridge fallback is viable to prototype. It does not claim that no future Quickshell version could add direct support.

## 6. Dependency matrix

Versions below were observed from crates.io on 2026-11-28. They are starting points, not license to ignore MSRV or transitive changes.

| Area | Recommended dependency | Rationale | Resource and startup trade-off | Rejected alternatives |
| --- | --- | --- | --- | --- |
| D-Bus service and proxy | `zbus 6.5.0` | Native types, match rules, service macros, active maintenance, MSRV 1.89. | Moderate transitive graph, but no Tokio and no C library D-Bus dependency; startup work is one connection. | `dbus` crate for sync/callback style with more system-library friction; hand-rolled wire protocol as unsafe and error-prone. |
| Wire values | `zbus::wire` from zbus | Deprecated standalone `zvariant` is merged into zbus 6. | No extra dependency; keeps variants aligned with the transport. | Direct `zvariant 5.15.1`, now deprecated. |
| Data model and JSON files | `serde 1.0.229`, `serde_json 1.0.154` | Stable, ubiquitous, deterministic serialization with explicit ordering. | Small runtime cost; JSON files are written rarely. | Manual JSON writer; any JSON string layer for D-Bus. |
| User YAML | `serde-saphyr 2.2.0` | Panic-free parsing, budgets, alias limits, duplicate-key policy; MSRV 1.89. | Larger than a minimal scanner, but parsing is rare and bounded; gate with Phase 1 spike. | `serde_yaml` archived; `serde_yml` deprecated. |
| YAML fallback | `yaml-rust2 0.13.2` | Fully YAML 1.2 compliant; MSRV 1.85. | Requires mapping events into the typed model manually; use only if serde-saphyr cannot enforce policy. | Markdown-style ad hoc parsers; regex over YAML text. |
| Directory watching | `notify 9.0.0` | Event-driven, watches directories, exposes `need_rescan`; MSRV 1.91. | Adds several small transitive crates and one watcher thread; no polling. | `inotify 0.11.5` as lower-level Linux-only fallback; periodic scans as polling. |
| String constraints | `regex 1.13.2` | Linear-time guarantee on untrusted input; MSRV 1.65. | Compile schema patterns once; no backtracking blowup. | Backtracking regex engines; custom pattern interpreter. |
| Structured errors | `thiserror 2.0.21` | Clear internal error variants and context for stable D-Bus error mapping. | Compile-time only. | `anyhow` for internal state errors where public mapping needs structure; stringly typed errors. |
| CLI | Implemented in `src/cli.rs` without an extra crate | Consistent verbs, help, error messages, and machine-readable output for the small command set. | A hand-written parser must keep usage errors and help text consistent. | `clap 4.6.10` if the command surface grows beyond the current hierarchy; `pico-args` or `lexopt` are smaller alternatives. |
| Random temp suffix and instance ID | `getrandom 0.4.3` with standard `OpenOptions` and `OpenOptionsExt::mode(0o600)` | Sufficient for random suffixes and daemon instance IDs. | Minimal; no UUID string dependency needed. | `uuid 1.29.3` unless the protocol requires RFC 4122 identifiers; predictable names. |
| Directory fsync and Unix file flags | `rustix 1.1.6` | Supports safe directory sync and precise Unix file operations without direct `libc` calls. | Small native wrapper; used only in persistence. | Direct `libc` unsafe calls; assuming `File::sync_all` on a directory is portable. |
| Test fixtures | `tempfile 3.27.0` as dev-dependency | Deterministic temporary XDG directories and corrupt/missing file fixtures. | Test-only; not in daemon runtime path. | Hand-managed temp paths with collision and cleanup risks. |
| Content comparison | No hash crate initially; compare canonical bytes | The daemon already retains last loaded/written bytes; byte comparison satisfies no-op write detection. | Avoids SIMD/hash initialization and an extra dependency. | `blake3 1.8.8` or `sha2 0.11.2` only if a persistent hash field is later required and measured. |

#### Rejected alternatives summary

- **Tokio:** unnecessary runtime threads and transitive dependencies; zruntime is sufficient until measured otherwise.
- **`zvariant` direct dependency:** deprecated in zbus 6; use `zbus::wire`.
- **`serde_yaml` / `serde_yml`:** archived or deprecated; incompatible with the maintenance requirement.
- **Polling watchers:** violate §2 and §17.
- **JSON-over-D-Bus envelopes:** violate native-type requirement.
- **Per-client daemon queues:** violate bus-owned backpressure model.
- **Database, shared memory, custom IPC, network API:** explicitly excluded by §21.
- **Large CLI frameworks beyond need:** `clap` is sufficient; no command framework on top of it.

The implemented direct runtime set is `zbus`, `futures-channel`, `futures-util`, `serde`, `serde_json`, `serde-saphyr`, and `regex`. The CLI reuses `serde_json` instead of adding a dedicated argument parser; no `clap` dependency was introduced. `notify`, `getrandom`, and `rustix` remain future options for hot reload and daemon packaging. This is intentionally small relative to the required behavior.

## 7. Unresolved questions and decisions needed

| Question | Status | Recommendation before implementation |
| --- | --- | --- |
| Quickshell transport | Resolved for installed environment: bridge fallback; direct QML generic D-Bus unavailable. | Phase 0 must prove `theosctl watch --json` bridge works; plugin is conditional. |
| Write permissions (§22) | Open. | Keep architecture §15.1 default: any same-UID peer may write declared writable keys or valid custom keys; do not add owner-only write gating without a proposal. Registration remains owner-checked. |
| Compatibility and downgrade (§9.6, §22) | Open. | Keep additive compatibility rule; reject YAML with newer `schema_version` and leave it untouched. Any breaking change requires `Session2`. |
| Ownership transfer | Open. | Defer. Do not add automatic takeover; a future explicit CLI migration command is safer. |
| Schema migration beyond `renames` and defaults | Open. | Keep v1 limited to `renames` and changed defaults; programs perform other migrations with ordinary writes. |
| Custom-key semantics | Open but specified enough for MVP. | Daemon bounds size, depth, count, and shape; owning program validates meaning. |
| Numeric limits and debounce | Open starting values. | Keep all constants in one limits module with comments and tests; tune only from Phase 9 measurements. |
| Snapshot serialization cache (§15.5) | Required but not yet designed. | Add a per-namespace serialized fragment cache keyed by namespace revision after correctness tests exist; invalidate only changed namespaces. |
| `theosctl watch --json` format | Defined in the CLI implementation. | One JSON object per line with `event`, `namespace`, `instance_id`, `from_revision`, `to_revision`, `origin`, `changes`, and `removed`; readiness is reported on stderr after the match rule is installed. |
| Diagnostic output | Open. | Keep human output readable and machine output explicit (`--json`); scripts must not depend on decorative formatting. |

## 8. Risks and mitigations

| Risk | Impact | Mitigation | Verification |
| --- | --- | --- | --- |
| YAML parser does not enforce YAML 1.2 core or rejects valid configs incorrectly. | Invalid config could become active, or valid config could be rejected. | Phase 1 policy spike with fixtures for `yes/no/on/off`, tags, anchors, aliases, duplicates, depth, and size. | Unit tests for every fixture before Phase 2. |
| Quickshell cannot consume native `a{sv}` directly. | Client work blocked or QML types become lossy. | Use `theosctl watch --json` bridge; keep singleton transport abstract. | Phase 0 method/signal round-trip. |
| zbus 6 API churn or feature misconfiguration. | Build failures, accidental Tokio dependency, missing match-rule support. | Pin zbus 6.5.0, minimal features, review upgrade guide before coding. | Cargo tree and integration tests assert signatures and match rules. |
| Persistence race captures an older revision after newer mutations. | Durable revision could regress or report wrong data. | Single in-flight writer; capture serialized bytes and revision together; monotonic durable revision. | Slow-writer fault injection with mutation flood. |
| Persistence failure after broadcast. | Clients may have acted on a change that is not on disk. | Follow §12: no rollback, `wait_durable` fails, `meta.persistence` reports health, retry with backoff. | Inject failure at each durability stage. |
| Watcher events coalesced or missed. | External edits not applied. | Watch directory, use `need_rescan`, compare content, reconcile on recovery. | Atomic replacement, rapid edits, watcher restart tests. |
| Foreign edits to overrides. | Daemon could overwrite user changes unknowingly. | Compare bytes before replacement; save one `.external` copy; warn. | Foreign-edit test with byte comparison. |
| Slow subscriber. | Daemon resource exhaustion if queues are kept. | Rely on bus match rules and quotas; no daemon event history. | 100-client test with one stalled subscriber. |
| D-Bus match-rule quota exhausted. | Subscriptions fail for clients. | Treat subscriptions as bus rules; report failures; do not create daemon-side subscriptions. | Test rule exhaustion on both `dbus-broker` and `dbus-daemon` if available. |
| Blocking filesystem work in IPC loop. | Signal latency spikes and UI stalls. | Persistence worker and bounded channels; no `fsync` in method path. | Inject slow `fsync`; measure `ConfigChanged` latency. |
| Oversized or deeply nested variants. | Unbounded allocation from untrusted peer. | Validate size and depth at the boundary before internal conversion. | Fuzz-like malformed-message tests. |
| Snapshot cache returns stale fragments. | Clients read old values after a change. | Cache keyed by namespace revision; invalidate affected namespaces in the same commit that increments revision. | Snapshot-after-mutation and multi-namespace tests. |
| Measurement before correctness. | Optimizing the wrong path. | Phases 1–8 prioritize correctness; Phase 9 measures and optimizes only observed bottlenecks. | Baselines recorded before each optimization. |

## 9. Module structure

The proposed crate layout follows architectural boundaries without creating a module for every type:

```text
sessiond/
  docs/
    architecture.md
    technical-report.md
  theos-sessiond/
    src/
      main.rs              # bootstrap, shutdown, signal handling
      app.rs               # owns state, dispatches commands, lifecycle
      config/
        path.rs            # dotted path parsing and validation
        value.rs           # bounded typed values and D-Bus conversion
        merge.rs           # defaults < user < overrides
        snapshot.rs        # effective snapshot and diff
        revision.rs        # global and namespace chains
      schema/
        model.rs           # schema file structure
        validate.rs        # schema and value validation
        registry.rs        # system/state schema loading and ownership
      persistence/
        writer.rs          # atomic write, fsync, rename, retry
        coalescer.rs       # debounce, maximum wait, dirty state
        durability.rs      # durable revision and persistence health
      registry/
        identity.rs        # program_id and sender verification
        lifecycle.rs       # register, unregister, active/inactive/dormant
      ipc/
        interfaces.rs      # Manager, Config, Registry service definitions
        methods.rs         # method handlers and error mapping
        signals.rs         # ConfigChanged, Persisted, reload signals
        peers.rs           # peer identity and rate-limit keys
      watch/
        directory.rs       # notify watcher and rescan handling
        reload.rs          # debounce, candidate reload, shadowing
      limits/
        budgets.rs         # named constants and payload checks
        buckets.rs         # token buckets
      diagnostics/
        status.rs          # meta namespace values
        errors.rs          # public error codes
  theosctl/
    src/
      main.rs              # command hierarchy and output formatting
      commands/            # get, set, reset, watch, schema, config, status
```

Core configuration behavior must remain testable without starting the daemon or connecting to D-Bus. The D-Bus layer should be a thin adapter over the config engine. Persistence and watchers should expose narrow command interfaces so the event loop never performs blocking I/O directly.

## 10. Testing strategy

| Level | Scope | Deterministic approach |
| --- | --- | --- |
| Unit | Paths, values, merge, schema validation, revisions, no-op diff, reset, namespace status, migration, error mapping, token buckets, limits. | Pure functions and in-memory fixtures; no bus or filesystem where avoidable. |
| Persistence | Atomic replacement, sorted bytes, file and directory sync, retry, corrupt/newer files, foreign edits, no-op write skip. | Temporary directories; injected writer failures; byte-level assertions. |
| Reload | Valid/invalid YAML, atomic replacement, rapid edits, truncated/deleted/recreated files, shadowing, watcher rescan. | Private filesystem fixtures; controlled debounce clock where possible. |
| D-Bus integration | Method behavior, exact signatures, signals, match rules, snapshot synchronization, revision gaps, instance ID changes. | Private session bus from `dbus-daemon --session --fork --print-address`; no desktop session dependency. |
| Ownership | Registration by matching/nonmatching IDs, owner crash, daemon restart with owner absent, identical and upgraded schema, dormant namespaces. | Controlled bus names and schema files; assert owner persistence and no config deletion. |
| Resource | 100 concurrent clients, snapshot and mutation floods, oversized payloads, malformed variants, slow subscriber, repeated reconnects. | Load generator with fixed limits; assert service remains responsive and limits are enforced. |
| CLI | Command parsing, help, exit codes, human output, `--json` output, applied versus durable reporting. | Spawn the built binary against a private bus; assert stable fields, not decorative formatting. |
| Regression | Every corrected bug. | Add a focused test that reproduces the original failure condition. |

Tests must verify observable behavior. A test that only asserts `Ok` is insufficient for persistence, revision, or durability behavior. Timing-dependent tests should use injected clocks, barriers, or explicit event ordering instead of sleeps wherever possible.

## 11. CPU and memory measurement methodology

All numbers are to be collected, not guessed. Record environment metadata with every measurement: kernel, CPU model, storage type, Rust version, zbus version, D-Bus broker, and whether the bus was private.

1. **Private harness.** Start a private session bus with `dbus-daemon --session --fork --print-address` and run the daemon with temporary `XDG_CONFIG_HOME`, `XDG_STATE_HOME`, and fixture schemas. This prevents interference from the user session.

2. **Idle CPU.** After startup and a settling period, sample the daemon PID for at least 60 seconds with `pidstat -p PID 1` and `perf stat -p PID -- sleep 60`. Record CPU percentage and context switches. Acceptance: no busy loop; idle CPU indistinguishable from measurement noise.

3. **Memory.** Read `/proc/PID/status` for `VmRSS` and `VmHWM`, and `/proc/PID/smaps_rollup` for `Pss`. Record idle, post-snapshot, 100-client load, and after-load idle. Compare against the repository's combined <300 MB budget; the daemon should be far below it, but only measured values may be reported.

4. **Startup.** Measure from activation request to successful `GetSnapshot` using a small client and a monotonic timestamp. Repeat at least 3 times and record median and p95. Use `systemd-analyze critical-chain theos-sessiond.service` for activation overhead and `strace -c -f` only when investigating unexpected startup cost.

5. **Snapshot and mutation latency.** Use `hyperfine --warmup 5` around representative `busctl --user call` commands for `GetSnapshot`, `Get`, `Set`, and `Flush`. For signal delivery, record commit and receive timestamps in an instrumented client and report p50/p95. The §17 target is under 10 ms for typical configuration; verify rather than assume.

6. **Write count and durability.** Trace a mutation sequence with `strace -f -e trace=openat,write,fsync,renameat,unlink` and count file writes. Acceptance: zero writes while idle, zero writes for unchanged serialized bytes, one atomic replacement per persisted batch, and no write on invalid reload.

7. **Slow-storage check.** Repeat persistence tests on a constrained loop device or deliberately slow filesystem target. Measure whether `ConfigChanged` latency remains independent of `fsync`; it must, because persistence is off-loop.

8. **Bus-limit check.** On this machine the installed `dbus-broker` launcher defaults are reported as 8 MiB maximum outgoing bytes, 64 outgoing Unix FDs, 64 connections per user, and 256 match rules per connection. Verify these values in the deployment before relying on them. Test both `dbus-broker` and `dbus-daemon` where available, because limits differ.

9. **Resource load.** Run 100 clients with match rules, snapshot bursts, mutation bursts, and one stalled subscriber. Record RSS, CPU, file descriptors, and service responsiveness. Acceptance: misbehaving clients are isolated by the bus and the daemon remains responsive.

10. **Optimization gate.** Introduce the §15.5 snapshot fragment cache only after snapshot cost is measured. Record before/after p50/p95, RSS, and code complexity trade-off. Revert if the gain is not measurable.

## 12. Staged roadmap

| Phase | Scope | Exit criteria |
| --- | --- | --- |
| Phase 0 | Quickshell prototype: `theosctl watch --json` bridge, one method call, one signal, `a{sv}` round-trip. | Bridge event received in QML with correct value and revision; reconnect works; no polling in QML. |
| Phase 1 | Config engine: schema loader/validator, layers, merge, revisions, instance ID, no D-Bus. | Unit tests cover validation, merge, no-op, reset, dormant behavior, and YAML policy fixtures. |
| Phase 2 | Persistence: atomic overrides/schema writes, durability tracking, coalescing, `Flush`. | Fault-injection tests pass; no idle writes; durable revision never regresses. |
| Phase 3 | D-Bus API and `theosctl`: get, set, reset, watch, validate, schema, config commands. | Method signatures and errors verified on a private bus; applied and durable results are distinct. |
| Phase 4 | Registration: `Register`, `Unregister`, ownership, `active`/`inactive`/`dormant`. | Owner identity verified via `GetNameOwner`; disappearance does not alter config. |
| Phase 5 | Client synchronization: match rules, chains, resynchronization, instance ID. | Snapshot/subscribe race and gap tests pass without polling. |
| Phase 6 | Resource protection: limits, rate limiting, payload caps, malformed input handling. | Flood and oversized-message tests pass; slow client does not affect others. |
| Phase 7 | Hot reload: watcher, debounce, transactional reload, shadowing, watcher recovery. | Invalid/truncated/rapid edits do not corrupt active state; valid edits commit once. |
| Phase 8 | Quickshell client singleton using the Phase 0 transport. | Components consume reactive cache only; no component parses files or creates its own watcher. |
| Phase 9 | Diagnostics and optimization driven by measurements. | Baselines and post-change measurements recorded; only justified optimizations retained. |

Phases 1–3 form the first useful vertical slice: a canonical daemon with a CLI. Phases 4–7 add the safety and lifecycle behavior required for multiple programs. Phase 8 should not begin before synchronization exists.

## 13. Verification of this report

This report is verified with task `task-20261128-sessiond-tech-report` under `docs/verification/tasks/`. Criteria check report presence, full architecture-section mapping, invariant coverage, dependency rationale, Quickshell evidence, measurement methodology, implementation plan, and absence of daemon source. Evidence is stored under `docs/evidence/task-20261128-sessiond-tech-report/`.

## 14. Conclusion

The architecture is implementable with a small, well-understood Rust dependency set. The key decisions are to use zbus 6 directly with native variants, keep Tokio out unless measurement justifies it, gate the YAML parser with strict policy tests before building on it, and treat persistence as an off-loop worker with explicit durability reporting. Quickshell's generic D-Bus path is not available in the installed environment, so the `theosctl watch --json` bridge is the recommended MVP transport. Proceed in the architecture's phase order, preserve the invariants listed above, and optimize only after criterion-level measurements.

## Appendix A — Evidence sources

Local commands and artifacts:

- `git status --short --branch` in `sessiond`: no commits on `master`; only `AGENTS.md` and `docs/` present.
- `rustc --version`: `rustc 1.100.0 (0ef1bc386 2026-11-09)`.
- `cargo --version`: `cargo 1.100.0 (3acc79c0c 2026-11-05)`.
- `quickshell --version`: `Quickshell 0.3.2 (revision , distributed by Arch Linux)`.
- `qml6 --verbose`: Qt 6.12.0 x86_64 release build.
- `command -v busctl dbus-send dbus-daemon dbus-broker quickshell qml6`: all found.
- `/tmp/opencode/qsprobe/shell.qml` probe output: `Qt.dbusCall=undefined`, `Qt.dbusConnect=undefined`, `Qt.dbusSignal=undefined`.
- `/usr/lib/qt6/qml/Quickshell/DBusMenu/qmldir`: D-Bus-specific module, not a generic bus client.

Documentation and registry sources queried on 2026-11-28:

- <https://docs.rs/zbus/6.5.0/zbus/>
- <https://docs.rs/crate/zbus/6.5.0/source/Cargo.toml>
- <https://z-galaxy.github.io/zbus/upgrading-to-6.html>
- <https://docs.rs/zvariant/5.15.1/zvariant/> (deprecation notice)
- <https://docs.rs/serde-saphyr/2.2.0/serde_saphyr/>
- <https://docs.rs/yaml-rust2/0.13.2/yaml_rust2/>
- <https://docs.rs/notify/9.0.0/notify/>
- <https://docs.rs/inotify/0.11.5/inotify/>
- <https://docs.rs/regex/1.13.2/regex/#untrusted-input>
- <https://docs.rs/clap/4.6.10/clap/>
- crates.io API metadata for `zbus`, `serde`, `serde_json`, `serde-saphyr`, `yaml-rust2`, `notify`, `inotify`, `thiserror`, `regex`, `clap`, `tempfile`, `getrandom`, `rustix`, `blake3`, `sha2`, and `uuid`.
- Quickshell 0.3.0 introduction documentation: <https://quickshell.org/docs/v0.3.0/guide/introduction>
- Third-party Quickshell Book D-Bus claim: <https://programmersd21.github.io/the_quickshell_book/part-12-advanced/dbus-integration> — not accepted because the local probe disproved the claimed symbols for this environment.
