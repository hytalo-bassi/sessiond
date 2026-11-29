# Theos Session Manager — Architecture Specification (MVP)


`theos-sessiond` is a session-level configuration service. One daemon holds the effective configuration of the Theos session. Quickshell, the OSD, the launcher, scripts and every other program read it and subscribe to it over D-Bus instead of parsing files. This MVP covers configuration only; runtime state is deferred (§21).

## 1. Purpose and MVP Scope

The daemon provides:

- Layered configuration: schema defaults, a user-edited YAML file, and daemon-written overrides.
- One-call initial retrieval and push-based updates, with revisions and resynchronization.
- Transactional hot reload of external edits.
- Extensible namespaces: any program can register a schema and own its namespace.
- Atomic, durable persistence with few disk writes.
- Bounded resource use per client, and near-zero idle cost.
- Minimal dependencies, with no desktop-environment or shell dependency.

| In the MVP | Deferred (§21) |
| --- | --- |
| `config.*`, `extensions.*` and read-only `meta` namespaces | `state.*` runtime namespaces and runtime providers |
| Schema files, custom keys, ownership, registration | Runtime batching and latest-value coalescing |
| Layered configuration, overrides, hot reload | Notification-style events, derived state, event journal |
| D-Bus API, revisions, resynchronization |  |
| `theosctl` command-line client |  |

---

## 2. Principles

1. The daemon is the canonical authority for the effective session configuration.
2. Clients read from the daemon and never parse configuration files themselves.
3. Configuration is layered, and the daemon never writes the file the user edits.
4. User configuration is YAML. Files written by the daemon (overrides, schemas) are JSON.
5. D-Bus is the only IPC. Payloads use native D-Bus types.
6. Changes are revisioned: a global revision, plus a `from`/`to` chain per namespace.
7. Changes are applied and broadcast first; durability is reported separately.
8. Reload is transactional: invalid configuration never replaces the active configuration.
9. Neither clients nor the daemon poll.
10. Resource use per client is bounded, and one bad client cannot affect the others.
11. Reading needs no registration. Writing is validated against a schema.
12. A program's lifecycle never determines the lifecycle of user configuration.
13. Prefer simplicity and measured performance to premature optimization.
14. No database, shared memory, custom protocol or network API.

---

## 3. Architecture Overview

```text
 Quickshell    OSD    Launcher    scripts    theosctl
     |          |        |           |          |
     +----------+--------+-----------+----------+
                         |
                 session bus (D-Bus)
                         |
                 org.theos.Session1
                         |
                   theos-sessiond
        +----------------+-----------------+
        |                |                 |
  Schema registry   Config engine    Client limits
        |                |
  schemas.d/ (JSON)   config.yaml + overrides.json
                         |
                 directory watcher (hot reload)
```

Responsibilities:

- **Schema registry:** loads, validates and persists schema files; enforces ownership.
- **Config engine:** merges layers, validates, commits changes, tracks revisions, watches files.
- **Persistence:** atomic writes of overrides and schemas, durability tracking.
- **Client manager:** rate limits, payload limits, and diagnostics. Subscriptions are bus match rules.

---

## 4. Daemon

**Name:** `theos-sessiond`.

**Language:** Rust preferred, subject to evaluating the D-Bus, filesystem-watching, JSON, YAML and async libraries. Priorities: low idle consumption, fast startup, small dependency footprint, reliable asynchronous IPC, safe concurrency, robust file handling. The daemon never spawns processes for ordinary requests.

**Lifecycle**

- Runs as a systemd user service (`Type=dbus`) with a D-Bus activation file, so the first client starts it.
- Loads schemas and configuration first, and acquires `org.theos.Session1` only when the initial state is ready. A client that can see the name can rely on it.
- Handles clients connecting and disconnecting at any time.
- Recovers from invalid configuration and watcher failures.
- Attempts a final persistence flush on orderly shutdown.
- Does not launch other programs. Systemd user units or the session start them.

---

## 5. Data Model

### 5.1 Layers

The effective configuration is built as **schema defaults < user config < overrides**.

| Layer | Location | Format | Written by |
| --- | --- | --- | --- |
| Schema defaults | Schema files (§6.3) | JSON | Packages and the daemon |
| User config | `$XDG_CONFIG_HOME/theos/config.yaml` (fallback `$HOME/.config/theos/config.yaml`) | YAML 1.2 | The user and their tools only |
| Overrides | `$XDG_STATE_HOME/theos/overrides.json` (fallback `$HOME/.local/state/theos/overrides.json`) | JSON | `theos-sessiond` only |

The daemon never writes the user's file, so comments and formatting are never lost and external edits cannot conflict with daemon writes. Overrides live in the state directory so dotfile repositories do not pick up runtime tweaks.

### 5.2 Namespaces and paths

- Namespaces are `config.<name>` (for example `config.panel`), `extensions.<ext_id>`, and `meta`.
- Paths are dotted. Each segment matches `[a-z][a-z0-9_]*`. Maximum 256 bytes. Segments are valid D-Bus name elements, so match rules can filter by namespace.
- The namespace of a key is its first two segments (`config.panel` for `config.panel.height`). `meta` is a single namespace.
- `ext_id` is the owner's `program_id` with dots replaced by underscores.
- Arrays are atomic values replaced whole; there are no index paths. Writes target leaves. Changes that must land together use `SetMany`.
- First-party namespaces include `config.core` (owned by the daemon), `config.theme`, `config.panel`, `config.osd`, `config.launcher`, `config.keybindings` and `config.modules`. Their owners are named by shipped schemas.

### 5.3 Value types

Payloads use native D-Bus types. There is no JSON string layer.

| Value | D-Bus type | Notes |
| --- | --- | --- |
| object | `a{sv}` | Snapshots nest; change maps are flat |
| array | `av` | Atomic |
| string | `s` |  |
| bool | `b` |  |
| integer | `x` | Chosen by the schema |
| float | `d` | The daemon also accepts `x` where the schema expects a float, never the reverse |
| null | none | Represented by an absent key |

Qt delivers `a{sv}` as a `QVariantMap`, so QML can consume it directly.

### 5.4 Metadata

Read-only keys in the `meta` namespace:

- `meta.protocol_version`, `meta.daemon_version`, `meta.instance_id`, `meta.started_at`, `meta.capabilities`.
- `meta.namespaces`: one entry per namespace with owner, status and `schema_version`.
- `meta.persistence`: status (`ok` or `failing`), last error code, `dirty_since_revision`, next retry.

Changes to `meta` are announced as ordinary `ConfigChanged` events.

---

## 6. Namespaces, Ownership and Schemas

### 6.1 Program identity

- A program is identified by a stable `program_id` in reverse-DNS form (`org.theos.panel`), not by its D-Bus unique name, which changes on every start.
- It must own a well-known bus name equal to its `program_id`. The daemon verifies this with `GetNameOwner` against the message sender, so the bus guarantees at most one live instance per ID.
- This prevents accidents and duplicate instances. It is not protection against a hostile app of the same user (§15).

### 6.2 Registration and ownership

Programs that only read configuration never register. A program that defines a namespace calls `Register`. It succeeds if the namespace is undefined, or its recorded owner is the caller's `program_id`. Otherwise it fails with `NAMESPACE_CONFLICT`. Registration by the same owner is idempotent.

Ownership is recorded in the namespace's schema file, so it survives restarts:

- **First-party namespaces** ship a schema in the system schema directory that names their owner.
- **Extensions:** `extensions.<ext_id>` can only be registered by the program whose `program_id` matches.
- **Any other namespace:** first registration wins, and the owner is written to the schema file.

### 6.3 Schema files

Every namespace's schema is a JSON file, so schemas, defaults and ownership exist before the program ever runs.

| Directory | Written by | Purpose |
| --- | --- | --- |
| `/usr/share/theos/schemas.d/` (read-only) | Packages | Shipped schemas for first-party and packaged programs |
| `$XDG_STATE_HOME/theos/schemas.d/` (fallback `$HOME/.local/state/theos/schemas.d/`) | `theos-sessiond` | Schemas written at registration |

One file per namespace, named `<namespace>.json`. If both directories define a namespace, the system file fixes the owner and its declared keys. A registration may add keys and raise `schema_version`, but may not change the owner or remove or retype a system-declared key.

```json
{
  "schema_version": 1,
  "namespace": "config.panel",
  "owner": "org.theos.panel",
  "custom": false,
  "keys": {
    "height": {"type": "int", "default": 32, "min": 16, "max": 128},
    "position": {"type": "enum", "values": ["top", "bottom"], "default": "top"},
    "enabled": {"type": "bool", "default": true},
    "widgets": {"type": "array", "items": "string", "max_items": 32, "default": []}
  }
}
```

| Field | Meaning |
| --- | --- |
| `schema_version` | Integer, required |
| `namespace` | Must match the file name |
| `owner` | The owning `program_id` |
| `custom` | Boolean, default `false` (§6.4) |
| `keys` | Map of key name to definition |
| `renames` | Optional map of old path to new path, applied on migration |

Key definition:

- `type`: `bool`, `int`, `float`, `string`, `enum`, `array` or `object`.
- `default`: required for declared keys.
- `writable`: default `true`.
- `description`: optional text for tooling.
- Constraints by type: `min` and `max` (numbers); `min_length`, `max_length` and `pattern` (strings); `values` (enum); `items` (a type name) and `max_items` (arrays); `keys` (nested definitions, for objects).

Rules:

- A default that violates its own constraints makes the file invalid.
- Patterns use a linear-time regex engine.
- Cross-field rules are not part of v1 schemas. Validation is per key across the layers.
- Migration in v1 covers `renames` and changed defaults. Anything else is done by the program with ordinary writes.

### 6.4 Custom keys

With `custom: true`, a namespace accepts keys that its `keys` map does not declare, with types that were not declared.

- **`custom: false` (default):** an undeclared key is rejected with `UNKNOWN_KEY` on writes, and reported when found in `config.yaml` or the overrides file. Typos in core namespaces stay visible.
- **`custom: true`:** undeclared keys are accepted. Values may be scalars, arrays, and nested objects up to the depth limit.
- Declared keys are always fully validated, and a custom key can never reuse a declared name.
- The type comes from the value (the D-Bus variant or the YAML value) and is not locked. The daemon checks that the value is bounded and well-formed; the owning program validates its meaning.
- Custom keys have no default. `Reset` on one with no user value removes it and announces it in `removed`.
- Custom writes use the same pipeline, rate limits and overrides storage as declared keys.

| Limit | Initial value |
| --- | --- |
| Custom keys per namespace | 256 |
| Size of one value | 16 KiB |
| Nesting depth | 8 |
| Total size of the overrides file | 256 KiB |
| Schema file size | 64 KiB |

A write that exceeds a limit fails with `INVALID_VALUE`.

### 6.5 Namespace status and program disappearance

| Status | Schema | Program | Config |
| --- | --- | --- | --- |
| `active` | Loaded | Live | Served, writable |
| `inactive` | Loaded | Gone | Served, writable |
| `dormant` | No valid schema file | Any | On disk only |

When a program disappears (`NameOwnerChanged` for its `program_id` with an empty new owner, or an explicit `Unregister`):

- **Configuration is untouched.** It stays in the files and in memory, remains readable and writable, is validated against the loaded schema, and is still persisted. No config revision.
- **Ownership is kept**, so another program cannot take the namespace.
- The status becomes `inactive`, announced through `meta.namespaces`.

Intent and presence stay separate. In this configuration, `enabled` is what the user wants:

```yaml
config:
  panel:
    height: 32
    position: top
    enabled: true
```

If the panel crashes, all three values stay as written and `enabled` stays `true`. The daemon does not launch programs, so systemd or the session starts them, and the program or launcher reads `enabled`.

**Dormant namespaces.** Values on disk for a namespace with no valid schema file are:

- preserved verbatim, never deleted, rewritten or reordered;
- not served by `GetSnapshot`, `Get` or events, so clients never see unvalidated data;
- not writable (`UNKNOWN_KEY`);
- reported in `meta.namespaces`.

When the owner registers a valid schema, the namespace becomes `active` and its configuration appears in one revision. Stored values that fail the schema are dropped individually and reported, and their keys fall back to defaults.

### 6.6 Re-registration and migration

`Register` compares the submitted schema with the schema file:

- **Identical:** nothing is written and no revision is produced.
- **Newer `schema_version`:** the daemon validates it, applies `renames` and default changes to stored values, writes the file atomically (§12.3), and publishes the resulting effective changes in one revision.
- **Older `schema_version`:** rejected with `UNSUPPORTED_PROTOCOL`.

Schema files are never deleted automatically, because stored values depend on them. `theosctl schema prune` removes schemas that have no values and no live owner.

---

## 7. Configuration Files

### 7.1 User config (YAML)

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
  launcher:
    max_results: 10
    fuzzy_search: true
```

- YAML 1.2 core schema only: `yes`, `no`, `on` and `off` are strings, not booleans.
- No custom tags. Anchors and aliases are rejected. Duplicate keys are rejected.
- Limits: 1 MiB file size, nesting depth 32.
- Typing is strict: values must match the schema type, with no coercion from strings.
- A missing file is valid and defaults apply. The daemon never creates or modifies it. `theosctl config init` may generate a commented template from the registered schemas.
- The complete file is parsed and validated before use; partial loads are never exposed.
- Use a maintained YAML parser; `serde_yaml` is archived.

### 7.2 Overrides (JSON)

```json
{
  "schema_version": 1,
  "overrides": {
    "config.theme.accent": "#f38ba8",
    "config.osd.duration": 1500
  }
}
```

- A flat map of dotted path to value. Only the minimal difference from the lower layers is stored: if a mutation produces a value equal to the lower layers, the entry is removed.
- Written only by the daemon, with mode `0600`, using the procedure in §12.3. Compact, with sorted keys, so identical content yields identical bytes.
- Not hot-reloaded. An absent file means no overrides.

### 7.3 Provenance and shadowing

Overrides win over the user file. When the user edits a key that has an override, the effective value does not change and the key is reported as shadowed. `GetLayers` returns the default, user and override value of a key, so `theosctl` can say where a value comes from. `Reset` removes the override so the user's value applies again.

---

## 8. Loading and Merging

The effective configuration is built in this order:

1. Load schema files (system directory, then state directory) and validate them.
2. Build the default configuration from the schemas.
3. Load `overrides.json` and validate each entry against its schema.
4. Parse and validate the complete `config.yaml`.
5. Apply user values over the defaults, then overrides over both.
6. Produce a complete effective snapshot.
7. Publish only after it is ready.

Unknown keys follow the namespace's `custom` flag (§6.4). Keys for namespaces without a valid schema are kept as dormant values (§6.5). Invalid values never silently corrupt the effective configuration: an invalid user file leaves the previous valid configuration in place (or the defaults, at startup), and the error is reported.

---

## 9. D-Bus API

### 9.1 Names

| Item | Value |
| --- | --- |
| Bus | Session bus |
| Service name | `org.theos.Session1` |
| Object path | `/org/theos/Session1/Manager` |
| Interfaces | `org.theos.Session1.Manager`, `.Config`, `.Registry` |

Interfaces are versioned through the service and interface names and are introspectable. There are no request IDs: D-Bus method replies are already correlated by the bus.

### 9.2 Methods

| Interface | Method | Signature | Notes |
| --- | --- | --- | --- |
| Manager | `GetSnapshot` | `(as namespaces) → (s instance_id, t revision, a{st} namespace_revisions, a{sv} data)` | Empty list means everything |
| Manager | `Get` | `(s path) → (t revision, v value)` |  |
| Manager | `GetSchema` | `(s namespace) → a{sv}` | Machine-readable schema of a namespace |
| Manager | `GetLayers` | `(s path) → a{sv}` | Default, user and override values present |
| Config | `Set` | `(s path, v value, a{sv} options) → (t revision, b durable)` |  |
| Config | `SetMany` | `(a{sv} values, a{sv} options) → (t revision, b durable)` | Atomic, one revision |
| Config | `Reset` | `(s path, a{sv} options) → (t revision, b durable)` | Removes the override |
| Config | `Reload` | `() → ()` | Rereads the user file and system schemas; coalesced |
| Config | `Flush` | `() → t durable_revision` |  |
| Registry | `Register` | `(s program_id, s namespace, a{sv} schema) → t revision` | The schema has the structure of §6.3 |
| Registry | `Unregister` | `(s namespace) → ()` | Same effect as the program disappearing |

Options: `expected_revision` (`t`) and `wait_durable` (`b`, default false). `expected_revision` is compared with the last-changed revision of the target namespace, so unrelated changes do not cause conflicts.

Example:

```text
busctl --user call org.theos.Session1 /org/theos/Session1/Manager \
  org.theos.Session1.Config Set 'sva{sv}' config.theme.accent s '#f38ba8' 0
```

### 9.3 Signals

| Interface | Signal | Signature |
| --- | --- | --- |
| Config | `ConfigChanged` | `(s namespace, s instance_id, t from_revision, t to_revision, s origin, a{sv} changes, as removed)` |
| Config | `Persisted` | `(s instance_id, t durable_revision)` |
| Config | `ConfigReloaded` | `(t revision, as namespaces, as shadowed_paths)` |
| Config | `ConfigReloadFailed` | `(s code, s message)` |

- `namespace` is deliberately the first argument so that `arg0` match rules filter by namespace.
- `origin` is `set`, `reset`, `reload`, `schema` or `system`. Clients ignore unknown origins.
- `changes` holds only the changed leaves, as flat dotted paths. `removed` lists paths that no longer exist (custom keys whose last value was reset). Declared keys always fall back to a lower layer.
- `ConfigReloadFailed` does not change the revision.

```text
ConfigChanged('config.theme', 'a42c6e…', 101, 104, 'set', {'config.theme.accent': <'#f38ba8'>}, [])
```

Read as: `config.theme` last changed at revision 101, and this commit is revision 104.

### 9.4 Subscribing

Subscribing is adding a bus match rule on the namespace in `arg0`. There are no `Subscribe` or `Unsubscribe` methods.

```text
type='signal',interface='org.theos.Session1.Config',member='ConfigChanged',arg0='config.panel'
```

`arg0namespace` prefix matching also works, because namespace identifiers are valid D-Bus name elements.

### 9.5 Errors

Errors are D-Bus errors named `org.theos.Session1.Error.<Code>`, with a short message and, where relevant, `current_revision=N`. Messages never expose sensitive internals.

`INVALID_CONFIG`, `SCHEMA_VALIDATION_FAILED`, `UNKNOWN_KEY`, `READ_ONLY_KEY`, `INVALID_VALUE`, `REVISION_CONFLICT`, `PERSISTENCE_FAILED`, `RELOAD_FAILED`, `RATE_LIMITED`, `UNSUPPORTED_PROTOCOL`, `NAMESPACE_CONFLICT`.

### 9.6 Compatibility rules (proposed)

- Additive changes (new methods, signals, fields, origins, error codes) do not bump the version. Clients ignore unknown fields and origins.
- Removals and semantic changes require `org.theos.Session2`, with the old service served in parallel during a transition.
- `meta.protocol_version` advertises the current version.

---

## 10. Revisions and Synchronization

### 10.1 Global revision

Every committed change set receives a monotonically increasing global revision `G`. It increases only when the effective configuration changes. No-op mutations get no revision, and related changes are batched into one revision.

### 10.2 Namespace chains

Each namespace `N` tracks `last_changed(N)`, the `G` of the last commit that touched it. An event for `N` carries:

- `from_revision`: the previous `last_changed(N)`.
- `to_revision`: the `G` of this commit.

A commit that touches several namespaces emits one signal per namespace, consecutively, all with the same `to_revision`. A namespace's first event has `from_revision = 0`, which also covers namespaces registered mid-session.

| Revision | Commit | Events |
| --- | --- | --- |
| 100 | Initial state | none |
| 101 | `config.theme.accent` set | `config.theme` 100→101 |
| 102 | `config.osd.duration` set | `config.osd` 100→102 |
| 103 | `config.osd.duration` set | `config.osd` 102→103 |
| 104 | `SetMany` on theme and panel | `config.theme` 101→104, `config.panel` 100→104 |

A client subscribed only to `config.osd` sees 100→102 then 102→103 and detects no gap, even though the global revision moved for unrelated reasons.

### 10.3 Instance ID

The daemon generates an instance ID at startup, and it changes on every restart. It appears in snapshots and signals. Clients also watch `NameOwnerChanged` for the service name.

### 10.4 Client synchronization

1. Add match rules for every namespace of interest and start buffering events.
2. Call `GetSnapshot(namespaces)` and receive `instance_id`, `revision`, `namespace_revisions` and `data`.
3. Install the snapshot and set the local revision of each namespace from `namespace_revisions`.
4. Discard buffered events whose `to_revision` is at most the snapshot revision of their namespace, or whose `instance_id` differs.
5. Apply the remaining buffered events in order, then live events. An event is applied only if `from_revision` equals the local revision of its namespace; the local revision then becomes `to_revision`.
6. In any other case, resynchronize from step 2. The match rules stay in place.

Because the rules exist before the snapshot is requested, no change can be missed, and the discard rule removes duplicates. No atomic subscribe-and-snapshot call is needed.

### 10.5 Resynchronization triggers

- A `from_revision` mismatch.
- A changed `instance_id`, or `NameOwnerChanged` for the service.
- A malformed or unexpected event.
- A bus reconnection.
- Disconnection by the bus for exceeding its output quota.

### 10.6 Durable revision

`durable_revision` is the highest revision whose changes are on disk. It is reported by `Persisted`, `Flush` and `meta.persistence`. It is independent of the namespace chains and never gates broadcasting.

---

## 11. Mutations

A mutation is acknowledged when it is **applied and broadcast**, not when it is durable. `Set`, `SetMany` and `Reset` follow one pipeline:

1. Apply rate and size limits (§15).
2. Verify the target key exists (declared, or allowed by `custom`) and is writable.
3. Verify the value type and the schema constraints.
4. If `expected_revision` is supplied, compare it with the last-changed revision of the target namespace.
5. Build a candidate effective configuration with the change applied, and validate it.
6. If the effective value is unchanged, return the current revision with no broadcast and no new revision.
7. Commit to memory: update the overrides layer (insert the entry, or remove it if the value equals the lower layers), update the effective configuration, and increment `G`.
8. Broadcast `ConfigChanged` for each affected namespace, with `origin` set to `set` or `reset`.
9. Mark the overrides layer dirty and schedule persistence (§13).
10. Reply with `(revision, durable=false)` immediately.

With `wait_durable`, the reply is deferred until `durable_revision` reaches the mutation's revision. If persistence fails first, the reply is `PERSISTENCE_FAILED`. The mutation stays applied and broadcast either way.

`SetMany` is atomic: every value validates or none apply, with one revision and one event per affected namespace. `Reset` removes the override, and the broadcast carries the lower layer's value (or lists the key in `removed` for a custom key).

Unknown, read-only, invalid or unauthorized keys are rejected. The API provides no arbitrary filesystem access, shell execution or command execution.

---

## 12. Persistence and Durability

### 12.1 Scope

The daemon writes two things: `overrides.json` (on every persisted mutation) and schema files (on registration). It never writes the user's `config.yaml`.

### 12.2 Applied versus durable

- **Applied:** committed in memory, revisioned and broadcast.
- **Durable:** present on disk. Reported by `durable_revision`, the `Persisted` signal and the `durable` field in replies.

A change is durable only after the procedure below succeeds, and the system never claims otherwise.

### 12.3 Atomic persistence

Persistence runs off the event loop, with at most one operation in flight.

1. Capture the current revision `R` and serialize the complete file deterministically.
2. If the bytes hash equal to the last persisted content, skip the write and go to step 8.
3. Create a temporary file in the same directory with `O_CREAT|O_EXCL`, mode `0600`, and a random suffix.
4. Write the complete contents and `fsync()` the file.
5. For overrides, run the foreign-modification check (§14.5).
6. Atomically `rename()` the temporary file over the target.
7. `fsync()` the containing directory.
8. Set `durable_revision = R`, emit `Persisted`, and complete `wait_durable` waiters with revision at most `R`.

Mutations that arrive during an operation mark the layer dirty again and are handled by the next one. Schema files use the same procedure, immediately and not debounced. The daemon never writes a canonical file in place.

### 12.4 Failure behavior

A change that has been broadcast cannot be taken back without flicker and revision churn, so failures do not roll back.

- The in-memory state stays authoritative and stays dirty.
- Retry with exponential backoff from 1 s up to 60 s.
- `wait_durable` waiters receive `PERSISTENCE_FAILED` on the first failed attempt.
- Health is published as `meta.persistence`, so UIs can show a warning.
- Detailed errors go to diagnostics only.
- Orderly shutdown makes one final attempt.

### 12.5 Crash window

Changes with a revision above `durable_revision` are lost if the daemon or machine dies. Other clients may already have acted on them. After a restart the instance ID changes, clients resynchronize, and they see the older value. This is acceptable for configuration. Clients that need a stronger guarantee use `wait_durable` or `Flush`.

### 12.6 Startup handling of files

- Stale temporary files are removed.
- A missing overrides file means no overrides.
- An unparseable overrides file is renamed to `overrides.json.corrupt-<unix_time>`; the daemon starts with no overrides and reports it.
- An overrides or schema file with a newer `schema_version` than supported is left untouched, and persistence of that file is disabled and reported as `UNSUPPORTED_PROTOCOL`, so nothing overwrites it.
- Invalid override entries are dropped individually and reported, except entries for namespaces that are currently dormant, which are preserved.
- An invalid schema file leaves its namespace dormant and is never deleted or rewritten.

---

## 13. Write Coalescing and Disk Health

The overrides layer holds only the latest value per path, so coalescing is inherent. Pending work is bounded by the number of writable keys.

- **Debounce:** trailing, 250–500 ms after the last mutation (tunable).
- **Maximum wait:** at most 5 s after the first unpersisted mutation, so a continuous slider drag still persists periodically (tunable).
- **Single operation:** one persistence operation in flight; mutations during it re-arm the timer.
- **No-op avoidance:** skip the write when the serialized bytes are unchanged.
- **Immediate persistence:** `Flush` and `wait_durable` bypass the debounce but still coalesce with whatever is pending.
- **No other writes:** none while idle, and none for reloads.
- **Shutdown:** attempt to persist pending changes.

Persistence latency never delays broadcast, so `fsync` cost cannot affect UI responsiveness. Measure write behavior on slow storage such as SD cards and cheap SSDs.

---

## 14. Hot Reload and External Edits

### 14.1 Watcher

The daemon watches the config directory, not just the file, because editors and tools replace files atomically (`config.yaml.tmp` renamed over `config.yaml`). Only events for `config.yaml` matter. Filesystem notifications are hints, not a source of truth: the daemon compares content, and reconciles after a watcher failure.

### 14.2 Reload flow

1. A change to `config.yaml` is seen; debounce.
2. Read and parse the complete file, validate it, and build a candidate user layer.
3. Recompute defaults < candidate user layer < current overrides, and validate the result.
4. Diff against the active effective configuration. If identical, do nothing.
5. Commit atomically with one revision. Emit `ConfigChanged` per affected namespace with `origin` `reload`, then `ConfigReloaded(revision, namespaces, shadowed_paths)`.

On any failure the previous configuration stays active and `ConfigReloadFailed` is emitted. Pending overrides are never invalidated by a reload. The `Reload` method triggers the same flow, and also rescans the system schema directory.

### 14.3 Shadowing

When an edit changes a key that has an override, the effective value does not change and the key appears in `shadowed_paths`. The user resolves it with `Reset`.

### 14.4 Validity across layers

An existing override that no longer validates after a reload is dropped and reported; the reload itself still succeeds.

### 14.5 Overrides file edited externally

This is unsupported, and the file is not watched. Before replacing it, the daemon compares the on-disk hash with the last content it loaded or wrote. On mismatch it copies the foreign file to `overrides.json.external` (one copy, latest wins), records a warning, and proceeds.

### 14.6 No self-write loops

The daemon writes only in the state directory, and the watcher looks only for `config.yaml` in the config directory. No self-write suppression is needed. If both directories resolve to the same path, the watcher still filters by file name.

### 14.7 Deleted config and watcher failure

A deleted or missing `config.yaml` is an empty user layer: the effective configuration is defaults plus overrides. This is reported as a reload, not a failure. If the watcher fails, the daemon reports it, attempts recovery, and reconciles the file when the watcher returns.

---

## 15. Access, Limits and Backpressure

### 15.1 Access

- Reading is open to any peer on the user's session bus. Clients can fetch snapshots, read keys and namespaces, read schemas, subscribe, and discover metadata, with no registration.
- Writing requires a declared writable key, or a custom key in a namespace with `custom: true`, and a value that validates.
- Clients cannot write arbitrary files, run commands, modify read-only keys, take over another program's namespace, bypass validation, or create unbounded pending mutations.
- The session bus is a boundary between users, not between programs of the same user. Validation and limits protect against buggy or runaway clients, not against a hostile program running as the same user. "Authorized" means a peer with the same UID on the session bus.

### 15.2 Limits

| Resource | Initial limit |
| --- | --- |
| Concurrent clients | Bus quotas apply (check dbus-broker and dbus-daemon defaults) |
| Subscriptions per client | Bus match-rule quota |
| Request payload | 64 KiB |
| Snapshot payload | 1 MiB |
| Snapshot rate | Burst 5, sustained 2 per second |
| Mutation rate | Burst 10, sustained 5 per second |
| Registration rate | Burst 3, sustained 1 per second |
| Reloads | 1 active, pending requests coalesced |
| Registered namespaces | 128 |
| Path length | 256 bytes |
| Custom-key limits | See §6.4 |

These are tunable starting points.

### 15.3 Rate limiting

Token buckets with independent limits for snapshots, mutations, registrations and reloads. Excess requests are rejected with `RATE_LIMITED` or coalesced, never queued indefinitely. Limits are keyed on the peer's UID and PID plus its unique name, with a global cap, so reconnecting does not reset a bucket. Malformed requests are rejected, and repeat offenders are penalized.

### 15.4 Backpressure

Signals are bus broadcasts, so the bus owns each client's delivery queue. A client that falls behind is disconnected by the bus, and every client detects missed events through the revision chains and resynchronizes (§10.5). The daemon keeps no per-client event queues and no event history.

### 15.5 Snapshot cost

Repeated snapshot requests without a change must not cause repeated serialization. The daemon caches serialized snapshot fragments per namespace and assembles them, invalidating only the namespaces that changed.

---

## 16. Startup and Recovery

1. Start the daemon and generate the instance ID.
2. Load and validate schema files (system, then state).
3. Build the default configuration.
4. Load and validate `overrides.json`.
5. Parse and validate `config.yaml`.
6. Produce the effective configuration and the initial snapshot.
7. Establish the directory watcher.
8. Acquire `org.theos.Session1` and accept requests.
9. Programs register afterwards; namespaces whose programs are absent are `inactive`.

Recovery:

- **Invalid configuration:** use defaults plus valid overrides, report the error, and never expose partial values.
- **Watcher failure:** report, retry, reconcile.
- **Daemon restart:** new instance ID, configuration reloaded from disk, and clients resynchronize with a fresh snapshot.

---

## 17. Performance Targets

These are goals to measure, not guarantees. Measure before optimizing.

| Metric | Target |
| --- | --- |
| Idle CPU | Essentially zero; no busy loops |
| Idle polling by clients | None |
| Initial synchronization | One call |
| Snapshot latency | Under 10 ms for typical configuration |
| `ConfigChanged` delivery | Under 10 ms after commit (no `fsync` in the path) |
| Idle disk writes | None |
| Writes for unchanged configuration | None |
| Slow client impact | Isolated by the bus |
| Invalid reload | No change to active state |
| Power loss during persistence | Old or new valid file, subject to filesystem and hardware guarantees |
| Excessive querying | Bounded by rate limits |

---

## 18. Quickshell and Client Integration

Quickshell uses one centralized singleton client for session configuration:

- Connect to the session bus, add match rules, fetch the snapshot, and follow §10.4.
- Keep a cached state with `instance_id`, per-namespace revisions and connection status; expose reactive properties to QML.
- Apply incremental changes to the cache, and replace it only on a snapshot.
- Reconnect automatically, avoid duplicate subscriptions, and handle malformed data safely.
- Components never create their own file watchers, never parse configuration files, and never poll.

**Feasibility risk.** It is not yet verified that QML can receive session-bus signals and call methods with `a{sv}` payloads directly. If it cannot, the options are a small C++ plugin, or a bridge process running `theosctl watch --json`. Prototype this before the client work (Phase 0).

---

## 19. Testing

**Functional:** snapshot retrieval, namespace and key reads, mutations, no-op handling, revision chains, match-rule subscriptions, resynchronization, reconnection.

**Schemas and ownership:** registration by a different ID, owner crash and restart, daemon restart with the program absent, re-registration with a changed schema, identical re-registration writing nothing, a corrupt schema file, a system and a registered schema that disagree, `Set` on a dormant key, each custom-key limit, `Reset` of a custom key producing `removed`.

**Hot reload:** normal and atomic-replacement edits, rapid successive edits, invalid YAML, invalid values, truncated and deleted files, recreation, watcher failure and recovery, no-op reload, shadowed keys.

**Persistence:** atomic replacement, file and directory sync, persistence failure after broadcast with retry, permission failure, disk full, interrupted write, simulated power loss at each stage, coalescing, `Flush`, `wait_durable`, corrupt and newer-version overrides, foreign edit of the overrides file.

**Resources:** 100 clients connecting at once, snapshot and mutation flooding, malformed and oversized requests, a slow subscriber, repeated reconnects, reload flooding, filtered subscribers with unrelated churn, the snapshot/subscribe race.

The system must stay responsive and recover cleanly, and a misbehaving client must not cause global resource exhaustion.

---

## 20. Roadmap

| Phase | Scope |
| --- | --- |
| 0 | Quickshell prototype: one D-Bus method call and one signal from QML |
| 1 | Config engine: schema loader and validator, layers, merge, revisions, instance ID (no D-Bus) |
| 2 | Persistence: atomic overrides and schema writes, durability tracking, coalescing, `Flush` |
| 3 | D-Bus API and `theosctl` (get, set, reset, watch, validate, schema) |
| 4 | Registration: `Register`, `Unregister`, ownership, `active`/`inactive`/`dormant` |
| 5 | Client synchronization: match rules, chains, resynchronization |
| 6 | Resource protection: limits, rate limiting, payload caps |
| 7 | Hot reload: watcher, debounce, transactional reload, shadowing |
| 8 | Quickshell client singleton |
| 9 | Diagnostics and optimization, driven by measurements |

---

## 21. Deferred Features

Not in the MVP, and not to be built until a concrete requirement justifies them:

- `state.*` runtime namespaces and runtime providers (audio, display, workspace, window, network, input), the `PublishState` method and the `Provider` interface name.
- Runtime batching (16–50 ms), latest-value coalescing, `origin = runtime`, and removal of runtime state when a provider disappears.
- A `persistent` flag in schemas (all configuration persists in the MVP).
- Restricted reading for sensitive state such as window titles.
- Notification-style events (for example, screenshot taken).
- Derived or computed state.
- A persistent event journal. JSONL remains only a possible output format of `theosctl watch --json`.

Design hooks kept so these can be added without breaking clients: the `state.*` prefix is reserved, clients ignore unknown origins, and the namespace chains already fit high-frequency state.

Also excluded: a database, shared memory, custom binary IPC, a TCP or network API, a plugin execution framework, a large dependency stack, a desktop-environment dependency, arbitrary shell or filesystem access through the API, unbounded queues or history, and complex permission systems for ordinary same-user access.

---

## 22. Open Questions

- **Quickshell:** can QML consume D-Bus signals and `a{sv}` directly, or does it need a plugin or bridge? (Phase 0.)
- **Write permissions:** per-namespace owner-only or allowlisted writes. More urgent because `custom: true` lets any client create keys.
- **Compatibility:** confirm the rules in §9.6, and define the downgrade rule for the user's YAML.
- **Ownership transfer:** how a program is renamed or replaced (proposed: an explicit `theosctl schema transfer`).
- **Schema migration** beyond `renames` and changed defaults.
- **Custom-key semantics:** the daemon bounds them but does not validate their meaning.
- **Tuning:** all numeric limits, the debounce and the maximum wait are starting points.

---

## 23. Final Decisions

| Area | Decision |
| --- | --- |
| Service | `theos-sessiond`, Rust preferred |
| IPC | D-Bus session bus: `org.theos.Session1`, `/org/theos/Session1/Manager` |
| Interfaces | `Manager`, `Config`, `Registry`; versioned and introspectable |
| Payloads | Native D-Bus types, no JSON strings or envelopes |
| Scope | Configuration only; runtime state deferred |
| Layers | Schema defaults < user YAML < daemon overrides (JSON) |
| User file | The daemon never writes it |
| Schemas | Persisted JSON files, with owner, keys, types and a `custom` flag |
| Ownership | Registered once, recorded in the schema file, kept when the program leaves |
| Program leaving | Namespace becomes `inactive`; configuration untouched |
| Revisions | Global revision plus per-namespace `from`/`to` chains |
| Subscriptions | Bus match rules on the namespace |
| Mutation order | Apply, broadcast, persist; durability reported separately |
| Persistence | Atomic writes with `fsync`; debounce 250–500 ms, 5 s maximum wait |
| Persistence failure | No rollback; retry with backoff; `meta.persistence` health |
| Hot reload | Directory watcher, debounce, transactional |
| Invalid config | Previous valid configuration stays active |
| Reading | Open to same-UID session clients |
| Writing | Schema-validated |
| Slow clients | Isolated by the bus; clients resynchronize |
| Client polling | None |
| Dependencies | Minimal; no database |
| Performance | Measure before optimizing |

---

## 24. Final Design Principle

Theos Session Manager is the single authority for effective session configuration. Clients read and subscribe. Programs register schemas and own namespaces. Mutations are validated, applied, broadcast and then persisted, with durability reported separately. External edits are validated before they become active. Every committed change is revisioned, and clients recover from missed updates through snapshots instead of polling.

The daemon must be quiet when nothing changes: no busy loops, no polling, no recurring disk writes, no unnecessary broadcasts, no unbounded resource use.
