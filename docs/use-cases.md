# Use cases

This guide shows what `theos-sessiond` is for and which interface to use. The
CLI is convenient for people and simple scripts. D-Bus or library integration
is needed for schema registration, atomic batches, layer provenance, and
revision-safe long-lived clients. The Rust library provides `SessionClient`
helpers for reads, ordinary mutations, snapshots, and `GetLayers`, plus
`SessionSync` for stateful clients; it does not provide helpers for `SetMany`
or registry methods.

For command syntax and output, see [`cli.md`](cli.md). For setup, file
locations, start and stop procedures, and application integration patterns, see
[`dbus-daemon-guide.md`](dbus-daemon-guide.md) and
[`user-guide.md`](user-guide.md).

## 1. Panel height

**Goal:** change a panel setting from a terminal and know whether it reached
disk.

**Interface used:** `theosctl`.

```sh
theosctl get config.panel.height
theosctl set config.panel.height 48 --wait-durable --json
theosctl get config.panel.height
```

Expected behavior:

- The set command validates the integer against the panel schema.
- The reply reports a new revision and `durable: true`.
- The new value is stored in daemon-owned overrides, not in the user's YAML.
- A no-op set to the same effective value returns the current revision without
  creating a new revision or signal.

If another client may be changing the same namespace, add
`--expected-revision` to make the write conditional.

## 2. User YAML edit

**Goal:** let a user edit `~/.config/theos/config.yaml` with an editor while
the daemon is running.

**Interface used:** filesystem plus hot reload; `theosctl` for inspection.

```yaml
schema_version: 1
config:
  panel:
    height: 40
```

Expected behavior:

- The directory watcher sees the save and coalesces rapid editor writes.
- The daemon validates the whole file before applying it.
- A valid, effective change produces one revision and `ConfigChanged` events.
- An invalid edit leaves the previous configuration active and emits
  `ConfigReloadFailed`.
- If a runtime override exists for the same path, the effective value does not
  change and the path is reported as shadowed. Run
  `theosctl reset config.panel.height` to let the YAML value apply.

This workflow is the reason the daemon never writes the user's YAML file:
comments and formatting belong to the user.

## 3. Namespace owner

**Goal:** let a program define a namespace, own its schema, and keep its values
after the program exits.

**Interface used:** D-Bus or library `Register`; `theosctl` for inspection.

A program with well-known bus name `org.theos.panel` registers a schema for
`config.panel`. Ownership is verified against the D-Bus sender and persisted in
the schema file. The namespace is `active` while the owner is live and
`inactive` when it disappears. Values, ownership, and writability are
unchanged by disappearance.

Inspection:

```sh
theosctl schema show config.panel
theosctl status --json
```

If the schema file is missing or invalid, the namespace is `dormant`: stored
values are preserved but hidden from snapshots and writes. Registering a valid
schema makes the values visible again and can apply renames and default
migrations in one revision.

There is no `theosctl register` command because registration must be verified
against the calling process's bus identity. A normal CLI process cannot safely
claim another program's identity.

## 4. Revision-safe client

**Goal:** keep an in-memory view of configuration correct across changes,
missed signals, daemon restarts, and bus disconnects.

**Interface used:** Rust `SessionSync` (recommended) or D-Bus match rules plus
`GetSnapshot`.

`SessionSync` installs match rules before taking the initial snapshot, buffers
events that arrive during that window, and applies only continuous
`from_revision → to_revision` chains per namespace. A gap, a new instance ID, a
malformed event, or a reconnection triggers a fresh snapshot. It does not poll.

Use `theosctl watch --json` only for simple bridges where missed events can be
accepted. A watcher has no history: after downtime, call `get`, take a
snapshot, or restart with `SessionSync`.

Example consumer flow:

1. Connect `SessionSync` to `config.panel`.
2. Read the initial state from `state()`.
3. Apply each event from `next()` to the UI or service.
4. Treat a resynchronization event as a full state replacement.

## 5. Atomic multi-key change

**Goal:** change several keys in one revision, or apply nothing.

**Interface used:** D-Bus `SetMany` directly; not available in `theosctl`, and
`SessionClient` does not currently provide a dedicated helper.

A panel layout change can include height, position, and enabled state. The
daemon validates every entry before committing. If any entry is invalid, none
apply and no revision is created. On success, one revision and one
`ConfigChanged` event per affected namespace are emitted.

Use ordinary `set` commands for independent changes. Use `SetMany` only when
partial application would be incorrect.

## 6. Operational check

**Goal:** confirm daemon health, durability, and reload behavior.

**Interface used:** `theosctl` plus D-Bus signals.

```sh
theosctl status --json
theosctl config flush --json
theosctl config reload --json
```

`status` exposes the instance ID, global revision, protocol version, and
persistence object. `meta.persistence` reports `ok`, `failing`, or `disabled`,
the durable revision, and whether state is dirty. `Flush` returns the highest
durable revision. `Reload` runs the same transactional reload used by the
watcher.

For continuous monitoring, subscribe to `Persisted`, `ConfigReloaded`, and
`ConfigReloadFailed` in addition to `ConfigChanged`. The CLI `watch` command
shows only `ConfigChanged`.

## 7. Provenance and debugging

**Goal:** determine whether a value comes from a default, the user's YAML, or
a runtime override.

**Interface used:** D-Bus `GetLayers` or `SessionClient::get_layers`; not
available in `theosctl`.

`GetLayers` returns `default`, `user`, and `override` values for one path. This
is useful when an edit appears to have no effect: it distinguishes a shadowed
user value from a rejected edit or a dormant namespace.

`theosctl schema show <namespace>` complements this by showing declared keys
and constraints.

## 8. Packaged defaults

**Goal:** ship configuration defaults with a package and let local edits win.

**Interface used:** schema files in `/usr/share/theos/schemas.d/`.

A package installs `<namespace>.json` in the system schema directory. The
daemon loads it at startup and on explicit `Reload`. The system file fixes the
owner and declared keys. A registration may add keys and raise the schema
version but may not change the owner or remove or retype system-declared keys.

User YAML then overrides only the values the user wants to change. Runtime
mutations override both.

## 9. Failure recovery

**Goal:** keep operating when persistence or the file watcher fails.

**Interface used:** daemon behavior plus `status` and signals.

- A failed persistence attempt leaves the mutation applied and broadcast. It
  retries with bounded exponential backoff and does not falsely report
  durability.
- An invalid reload never replaces active configuration.
- A watcher failure emits `ConfigReloadFailed`, retries, and reconciles when
  the watch is re-established.
- A corrupt overrides file is quarantined; a newer-version file is left
  untouched with persistence disabled for that file.
- A daemon restart produces a new instance ID. Long-lived clients should
  resynchronize from a snapshot.

See [`limitations.md`](limitations.md) for the guarantees that are deliberately
not provided.
