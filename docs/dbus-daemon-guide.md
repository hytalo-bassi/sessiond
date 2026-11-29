# D-Bus and daemon guide

This is the practical reference for running `theos-sessiond` and integrating with
it. It combines the daemon lifecycle, the public D-Bus contract, user commands,
and application integration patterns in one place. The authoritative behavioral
specification is [`architecture.md`](architecture.md); this page describes the
implemented behavior as of 2026-11-28.

Use this guide when you need to answer one of these questions:

- How do I start, stop, or test the daemon in a user session?
- What D-Bus name, object path, interfaces, methods, signals, and errors are
  public?
- How does a user read or change a setting?
- How does an application subscribe to changes, listen for signals, or edit
  configuration without races?

## Quick reference

| Item | Value |
| --- | --- |
| Bus | Session bus (`DBUS_SESSION_BUS_ADDRESS`) |
| Service name | `org.theos.Session1` |
| Object path | `/org/theos/Session1/Manager` |
| Interfaces | `org.theos.Session1.Manager`, `org.theos.Session1.Config`, `org.theos.Session1.Registry` |
| Daemon binary | `theos-sessiond` |
| Client binary | `theosctl` |
| User YAML | `$XDG_CONFIG_HOME/theos/config.yaml` or `~/.config/theos/config.yaml` |
| Daemon-owned overrides | `$XDG_STATE_HOME/theos/overrides.json` or `~/.local/state/theos/overrides.json` |
| D-Bus activation file | `$XDG_DATA_HOME/dbus-1/services/org.theos.Session1.service` |
| systemd user unit | `$XDG_DATA_HOME/systemd/user/theos-sessiond.service` |

The daemon is the only authority for effective configuration. Applications and
`theosctl` call the D-Bus API; they do not parse the YAML, schema files, or
overrides.

## D-Bus service

The service owns `org.theos.Session1` on the session bus and exposes one object
at `/org/theos/Session1/Manager`. The interfaces are introspectable, and all
values use native D-Bus types (`s`, `t`, `v`, `a{sv}`, and so on). IPC payloads
are bounded; there is no JSON serialization on the wire.

The bus activates the daemon when a client calls the service and no process owns
the name. Once a daemon owns the name, the bus routes calls to it instead of
starting a second process. The daemon requests the name with `DO_NOT_QUEUE` and
no replacement flags, so a second daemon cannot steal it.

### Methods

| Interface | Method | Signature | Purpose |
| --- | --- | --- | --- |
| `org.theos.Session1.Manager` | `GetSnapshot` | `(as) → (s,t,a{st},a{sv})` | Instance ID, revision, namespace revisions, and data. Empty `as` means all namespaces. |
| `org.theos.Session1.Manager` | `Get` | `(s) → (t,v)` | One effective value and the revision that produced it. |
| `org.theos.Session1.Manager` | `GetSchema` | `(s) → a{sv}` | Active schema of a namespace. |
| `org.theos.Session1.Manager` | `GetLayers` | `(s) → a{sv}` | Default, user, and override layers for one path. |
| `org.theos.Session1.Config` | `Set` | `(s,v,a{sv}) → (t,b)` | Validate and apply one value. |
| `org.theos.Session1.Config` | `SetMany` | `(a{sv},a{sv}) → (t,b)` | Validate and apply several values atomically. |
| `org.theos.Session1.Config` | `Reset` | `(s,a{sv}) → (t,b)` | Remove the daemon override for one path. |
| `org.theos.Session1.Config` | `Reload` | `() → ()` | Reread the user YAML and shipped schemas. |
| `org.theos.Session1.Config` | `Flush` | `() → t` | Request immediate persistence and return the durable revision. |
| `org.theos.Session1.Registry` | `Register` | `(s,s,a{sv}) → t` | Register a schema from a program that owns the matching bus name. |
| `org.theos.Session1.Registry` | `Unregister` | `(s) → ()` | Change namespace presence without deleting values. |

Mutation options are an `a{sv}` map. Supported entries are `expected_revision`
(`t`) and `wait_durable` (`b`, default `false`). Unknown options are rejected.
`expected_revision` is compared with the last-changed revision of the target
namespace, so unrelated changes in other namespaces do not cause conflicts.
`SetMany` commits all values or none; a no-op mutation does not create a
revision. `meta.*` values are readable but never writable.

A direct `busctl` read looks like this:

```sh
busctl --user call org.theos.Session1 /org/theos/Session1/Manager \
  org.theos.Session1.Manager Get s config.panel.height
```

A conditional write with `Set` looks like this. The final `0` is an empty
options dictionary:

```sh
busctl --user call org.theos.Session1 /org/theos/Session1/Manager \
  org.theos.Session1.Config Set 'sva{sv}' config.panel.height x 48 0
```

### Signals

| Interface | Signal | Signature |
| --- | --- | --- |
| `org.theos.Session1.Config` | `ConfigChanged` | `ConfigChanged(s,s,t,t,s,a{sv},as)` |
| `org.theos.Session1.Config` | `Persisted` | `Persisted(s,t)` |
| `org.theos.Session1.Config` | `ConfigReloaded` | `ConfigReloaded(t,as,as)` |
| `org.theos.Session1.Config` | `ConfigReloadFailed` | `ConfigReloadFailed(s,s)` |

`ConfigChanged` carries namespace, instance ID, `from_revision`, `to_revision`,
origin, changed leaf paths, and removed paths. The namespace is the first
argument so that `arg0` match rules can filter cheaply. `from_revision` is the
namespace's previous last-changed revision and `to_revision` is the new global
revision. Origins are `set`, `reset`, `reload`, `schema`, or `system`; clients
must ignore unknown origins. `Persisted` reports the instance ID and durable
revision. `ConfigReloaded` reports the revision, affected namespaces, and
shadowed paths. `ConfigReloadFailed` reports a stable code and message and does
not change the revision.

There is no `Subscribe` method and no retained signal history. Subscribing means
installing a D-Bus match rule before the events you care about occur. For one
namespace, the rule is:

```text
type='signal',interface='org.theos.Session1.Config',member='ConfigChanged',arg0='config.panel'
```

`arg0namespace` prefix matching also works. To watch live traffic from a terminal:

```sh
busctl --user monitor --match "type='signal',sender='org.theos.Session1',interface='org.theos.Session1.Config',member='ConfigChanged',arg0='config.panel'"
```

```sh
gdbus monitor --session --dest org.theos.Session1 --object-path /org/theos/Session1/Manager
```

### Errors

Failed methods return D-Bus errors named `org.theos.Session1.Error.<Code>` with
a short message and, where relevant, `current_revision=N`. Public messages do
not expose filesystem paths. Implemented codes include `INVALID_CONFIG`,
`SCHEMA_VALIDATION_FAILED`, `UNKNOWN_KEY`, `READ_ONLY_KEY`, `INVALID_VALUE`,
`REVISION_CONFLICT`, `PERSISTENCE_FAILED`, `RELOAD_FAILED`, `RATE_LIMITED`,
`UNSUPPORTED_PROTOCOL`, and `NAMESPACE_CONFLICT`. Clients should treat unknown
future codes as operation failures rather than crashing.

## Standalone daemon

`theos-sessiond` is the normal production process. It resolves paths from the
XDG environment, loads schemas and the user file, starts the persistence worker
and inotify watcher, registers the three interfaces, and only then acquires
`org.theos.Session1`. A visible name therefore means the service is ready.
Every failure before name acquisition is reported on stderr and exits without
publishing the service.

Options:

| Option | Meaning |
| --- | --- |
| `--system-schema-dir <DIR>` | Read shipped schemas from `DIR` instead of `/usr/share/theos/schemas.d`. |
| `-h`, `--help` | Show usage without connecting to D-Bus. |
| `-V`, `--version` | Show the version without connecting to D-Bus. |

Exit codes:

| Code | Meaning |
| --- | --- |
| `0` | Clean shutdown after `SIGTERM` or `SIGINT`; the final flush completed. |
| `1` | Startup or service failure before the bus name was acquired. |
| `2` | Invalid command-line usage. |
| `3` | Another process already owns `org.theos.Session1`. |

In short, exit code `0` is a clean stop, exit code `1` is a startup or service
failure, exit code `2` is invalid usage, and exit code `3` means another process
owns the service name.

The daemon never writes the user's YAML file. It writes JSON overrides and
registered schemas atomically under the state directory. A missing YAML file is
valid and means schema defaults apply. An invalid YAML edit leaves the active
configuration unchanged and emits `ConfigReloadFailed`.

## Start it

### Install the per-user service files

From the repository root:

```sh
make install-sessiond PREFIX=$HOME/.local
systemctl --user daemon-reload
```

This copies `theos-sessiond` and `theosctl` into `$PREFIX/bin`, renders the
absolute executable path into the D-Bus activation file, and installs the
`Type=dbus` systemd user unit. The generated D-Bus file contains
`Name=org.theos.Session1`, `Exec=$PREFIX/bin/theos-sessiond`, and
`SystemdService=theos-sessiond.service`. The unit declares
`BusName=org.theos.Session1` and suppresses restart for exit code `3`.

`DESTDIR`, `BINDIR`, `XDG_DATA_HOME`, `DBUS_SERVICES_DIR`, and
`SYSTEMD_USER_DIR` support staged packaging. Generated service files always
contain the final `BINDIR`, never the staging prefix.

### Start on demand

After installing the activation file, no manual start is required. Any client
method call starts the daemon:

```sh
theosctl get config.panel.height
busctl --user status org.theos.Session1
```

If the name already has an owner, the bus routes the call to that process and
does not launch another daemon. If startup fails, the caller receives a D-Bus
error and no owner is published.

### Start manually in the foreground

Useful for development or debugging:

```sh
theos-sessiond
```

The process stays in the foreground and logs errors to stderr. Press Ctrl+C to
stop it. A second manual launch while one daemon owns the name exits with code
`3`; it does not replace the healthy owner.

### Start through systemd user

The shipped unit can be started explicitly. Enabling it is optional: D-Bus
activation works from the installed service file alone.

```sh
systemctl --user start theos-sessiond.service
systemctl --user status theos-sessiond.service
journalctl --user -u theos-sessiond.service -f
```

With systemd activation available, the bus asks systemd to start the unit when
a client requests `org.theos.Session1`. A session bus without systemd
activation uses the `Exec` line directly.

## Stop it

Prefer an orderly stop so pending persistence work is flushed:

```sh
systemctl --user stop theos-sessiond.service
```

For a foreground process, press Ctrl+C. For a manually backgrounded process,
send `SIGTERM`:

```sh
kill -TERM 1234
```

Replace `1234` with the daemon PID. `SIGTERM` and `SIGINT` stop the watchers,
give the store worker a final flush, release the bus name by exiting, and return
exit code `0`. There is no D-Bus `Shutdown` method and no `theosctl` stop
command.

Do not use `SIGKILL` except as a last resort. A killed process cannot flush, so
applied-but-not-durable revisions may be lost. After a clean stop, the next
client request activates a fresh process. Durable configuration survives, but
the instance ID changes, so synchronizing applications must take a new
snapshot.

If `systemctl --user status theos-sessiond.service` reports exit code `3`,
another process owns the name. Do not repeatedly restart the unit; find the
existing owner with `busctl --user status org.theos.Session1`.

## Test it

### Build and automated checks

From the repository root:

```sh
cargo build --manifest-path sessiond/Cargo.toml
cargo test --manifest-path sessiond/Cargo.toml -- --test-threads=1
cargo fmt --manifest-path sessiond/Cargo.toml --all -- --check
cargo clippy --manifest-path sessiond/Cargo.toml --all-targets -- -D warnings
```

The integration tests start private buses, so serial execution keeps bus
lifetimes deterministic. To exercise activation specifically:

```sh
sh sessiond/tests/activation_install.sh
cargo test --manifest-path sessiond/Cargo.toml --test activation_integration -- --test-threads=1 --nocapture
make verify-task TASK_ID=task-20261128-sessiond-dbus-activation
```

The activation tests verify that `theosctl` can start the daemon, that a second
owner cannot replace the first, that a startup failure leaves no service
published, and that a fresh daemon is activated after an orderly exit.

### Isolated smoke check

Use a private session bus when you do not want to touch the running desktop
session. With the activation files installed under the current `XDG_DATA_HOME`,
create the watched config directory and run both checks inside the same bus
instance:

```sh
mkdir -p "${XDG_CONFIG_HOME:-$HOME/.config}/theos"
dbus-run-session -- sh -c 'theosctl status --json && busctl --user status org.theos.Session1'
```

The first command should activate the daemon and return a status object with an
instance ID and protocol version. The second command should then show
`org.theos.Session1` as owned. A separate `dbus-run-session` invocation creates
a fresh bus and exits when its command finishes, so keep related checks inside
one invocation.

### Criterion-level verification

Documentation and implementation work in this repository is verified by task.
The consolidated documentation task is:

```sh
make verify-task TASK_ID=task-20261128-sessiond-dbus-daemon-docs
make verify-status TASK_ID=task-20261128-sessiond-dbus-daemon-docs
```

Evidence is written under `docs/evidence/<TASK_ID>/` and is invalidated when
source files change.

## For users

`theosctl` is the supported command-line interface. It calls only the public
D-Bus API and never reads configuration files itself.

```sh
theosctl get config.panel.height
theosctl set config.panel.height 48 --wait-durable --json
theosctl reset config.panel.height --expected-revision 12
theosctl schema show config.panel
theosctl config reload --json
theosctl config flush --json
theosctl status --json
theosctl watch config.panel --json
```

Important behaviors:

- A `set` reply reports `revision` and `durable`. `durable: false` means the
  change was applied and broadcast but is not yet on disk. Use `--wait-durable`
  or `theosctl config flush` when disk confirmation matters.
- Use `--expected-revision` when another client may be writing the same
  namespace. A mismatch returns `REVISION_CONFLICT`.
- `reset` removes the daemon override so the YAML value or schema default
  applies again.
- `watch` prints `ConfigChanged` events after installing a match rule. It has no
  history and shows only current changes; use `get` or `status` to recover after
  downtime.
- Editing `$XDG_CONFIG_HOME/theos/config.yaml` is supported. The daemon watches
  the directory, validates the full file, and applies it only when effective
  state changes. It never rewrites the file.

Value prefixes `bool:`, `int:`, `float:`, `string:`, and `json:` remove type
ambiguity. Use `--` before a value that begins with `-`. Exit codes are `0` for
success, `1` for service or operation failures, and `2` for usage errors. See
[`cli.md`](cli.md) for the full command reference.

## For applications

Applications can use the D-Bus API directly or the Rust wrapper in this crate.
Both paths obey the same validation, revision, and durability rules.

### Read and edit configuration

For ordinary reads and single-value writes, use `SessionClient`:

```rust
use theos_sessiond::{mutation_options, SessionClient, Value};

async fn set_height() -> Result<(), Box<dyn std::error::Error>> {
    let client = SessionClient::connect().await?;
    let current = client.get("config.panel.height").await?;
    let options = mutation_options(Some(current.revision), false)?;
    let outcome = client
        .set("config.panel.height", &Value::Integer(48), &options)
        .await?;
    println!("revision={} durable={}", outcome.revision, outcome.durable);
    Ok(())
}
```

`SessionClient` helpers exist for `snapshot`, `get`, `get_schema`, `get_layers`,
`set`, `reset`, `reload`, and `flush`. There is no dedicated helper for
`SetMany` or registry methods; call them through the wrapped D-Bus connection or
a generic D-Bus library. `SetMany` is the correct choice when partial
application would be incorrect:

```sh
busctl --user call org.theos.Session1 /org/theos/Session1/Manager \
  org.theos.Session1.Config SetMany 'a{sv}a{sv}' \
  2 config.panel.height x 48 config.panel.position s top 0
```

The first `a{sv}` contains dotted paths and typed values; the second is the
options map. The example changes two paths in one revision with default
options.

Do not mutate `meta.*`; it is read-only. Do not hand-edit overrides or schema
files; call the API so validation and revisioning remain centralized.

### Subscribe and listen

Install match rules before taking the initial snapshot. This prevents a change
from being lost in the gap between the snapshot and the subscription. For a
revision-safe long-lived view, use `SessionSync`. It installs match rules before
the snapshot, buffers early signals, validates `from_revision → to_revision`
chains, and takes a fresh snapshot on a gap, a new instance ID, or a
reconnection. It does not poll.

```rust
use theos_sessiond::{SessionSync, SyncEvent};

async fn follow_panel() -> Result<(), Box<dyn std::error::Error>> {
    let mut sync = SessionSync::connect(vec!["config.panel".to_string()]).await?;
    println!("{:?}", sync.state().get("config.panel.height"));

    loop {
        match sync.next().await? {
            SyncEvent::Applied { namespace, paths, .. } => {
                println!("{namespace} changed: {paths:?}");
            }
            SyncEvent::Resynchronized { instance_id, revision } => {
                println!("fresh snapshot: {instance_id} at {revision}");
            }
            SyncEvent::Reconnected { instance_id, revision } => {
                println!("reconnected: {instance_id} at {revision}");
            }
            SyncEvent::ServiceUnavailable => {
                println!("no daemon owns the service name");
            }
        }
    }
}
```

For a custom connection, use `SessionSync::subscribe(client, namespaces)` and
then `initialize()`. On a private bus, call `set_bus_address` so reconnection
does not depend on process-wide environment variables.

If you only need a raw listener, add a match rule on `arg0` and treat signal
ordering yourself:

```sh
busctl --user monitor --match "type='signal',sender='org.theos.Session1',interface='org.theos.Session1.Config',member='ConfigChanged',arg0='config.panel'"
```

There is no retained history. A simple listener must recover missed state with
`GetSnapshot` or `theosctl get` at startup and after a daemon restart. A new
daemon publishes a new instance ID; do not mix cached state from two instance
IDs. Ignore unknown origins and unknown fields so additive protocol changes
remain compatible.

### Register a schema

A program that owns a well-known bus name can register a schema for its
namespace. The `program_id` argument is verified against the calling D-Bus
sender, and ownership is persisted with the schema. Disappearance of the owner
changes status from `active` to `inactive` but does not delete values or make
them unwritable. A namespace without a valid schema is `dormant`: stored values
are preserved but hidden. `Unregister` changes presence only; it does not erase
configuration.

Because registration depends on the caller's bus identity, `theosctl` does not
expose an equivalent command. Applications should call `Register` through their
own authenticated connection.

### Integration rules

- Treat the daemon as the single source of truth for effective values.
- Use native D-Bus types and keep payloads bounded.
- Use `expected_revision` for conditional writes and `wait_durable` only when
  disk confirmation is required.
- Treat applied changes and durable changes as different states; subscribe to
  `Persisted` if you need durability notifications.
- Recover from `ConfigReloadFailed` without assuming the active configuration
  changed.
- Reconnect and resynchronize after `NameOwnerChanged` indicates a new daemon
  instance.
- Do not parse the user YAML, system schema files, or overrides from a client.

## Related documentation

- [`user-guide.md`](user-guide.md) — configuration files, embedding, and
  troubleshooting.
- [`cli.md`](cli.md) — complete `theosctl` command and exit-code reference.
- [`use-cases.md`](use-cases.md) — workflows and interface selection.
- [`architecture.md`](architecture.md) — authoritative protocol and revision
  rules.
- [`limitations.md`](limitations.md) — guarantees that are deliberately not
  provided.
