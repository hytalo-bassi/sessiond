# `theosctl` manual

`theosctl` is the command-line client for the Theos Session Manager D-Bus
service. It calls only the public API. It never reads YAML, schema files, or
overrides, and it does not validate values locally; the daemon remains the
single authority.

This manual describes the implemented `theosctl` 0.1.0 behavior. Use
`theosctl --help` or `theosctl help <command>` for built-in help.

## Requirements

- An instance of the service on the session bus, started manually or by D-Bus
  activation after installing the bundled service file; see
  [`user-guide.md`](user-guide.md) and the combined operational reference in
  [`dbus-daemon-guide.md`](dbus-daemon-guide.md).
- `DBUS_SESSION_BUS_ADDRESS` pointing at the correct bus. All service commands
  use the session bus. `help` and `version` do not need a daemon.

Build the binary with:

```sh
cargo build --manifest-path sessiond/Cargo.toml
```

## Invocation

```text
theosctl [OPTIONS] <COMMAND> [ARGS]
```

Global options:

| Option | Meaning |
| --- | --- |
| `--json` | Emit machine-readable JSON on stdout and JSON errors on stderr. |
| `-h`, `--help` | Show help. `theosctl help <command>` shows command details. |
| `-V`, `--version` | Show version. |

Mutation options, accepted by `set` and `reset`:

| Option | Meaning |
| --- | --- |
| `--expected-revision N` | Require the target namespace revision to equal `N`. |
| `--wait-durable` | Wait for persistence before replying. |
| `--expected-revision=N` | Equivalent inline form. |

Global and mutation options may appear before or after the command. `--` stops
option parsing; every following token is positional. Use it when a value
starts with `-`, for example `theosctl set config.panel.label -- -draft`.

## Commands

### `theosctl get <path>`

Reads one effective value and the global revision that produced it. `meta.*`
paths are readable.

Text mode prints only the JSON representation of the value:

```sh
$ theosctl get config.panel.height
48
$ theosctl get config.panel.position
"top"
```

JSON mode:

```json
{"command":"get","path":"config.panel.height","revision":12,"value":48}
```

### `theosctl set <path> <value> [OPTIONS]`

Applies a validated mutation. The daemon validates the path, type, schema
constraints, writability, and optional expected revision before committing.

```sh
theosctl set config.panel.height 48
theosctl set config.panel.position string:top
theosctl set config.panel.modes 'json:["left","right"]'
theosctl set config.panel.height 48 --expected-revision 12 --wait-durable
```

Text output is `revision=N durable=true` or `revision=N durable=false`.
JSON output is:

```json
{"command":"set","revision":13,"durable":false}
```

`durable=false` means the change is applied and broadcast but not yet on disk.
It is not a rollback. Use `--wait-durable` or `theosctl config flush` when
durability matters. A no-op mutation returns the current revision and emits no
change signal.

### `theosctl reset <path> [OPTIONS]`

Removes the runtime override for one path. The lower layer's value becomes
effective again. For a custom key with no lower-layer value, the path is
reported as removed in the change signal.

```sh
theosctl reset config.panel.height
theosctl reset config.panel.extra --wait-durable --json
```

Output has the same shape as `set`, with `"command":"reset"`.

### `theosctl schema show <namespace>`

Reads the active schema of one namespace.

```sh
theosctl schema show config.panel
theosctl schema show config.panel --json
```

Text mode pretty-prints the schema map. JSON mode wraps it:

```json
{"command":"schema_show","namespace":"config.panel","schema":{...}}
```

Validation happens in the daemon. This command is for inspection.

### `theosctl config reload`

Rereads the user YAML file and shipped schemas in one transaction. Invalid
input leaves the active configuration unchanged and produces a
`ConfigReloadFailed` signal; the command itself reports whether the reload
request completed.

```text
reloaded
{"command":"config_reload"}
```

### `theosctl config flush`

Requests immediate persistence and returns the highest durable revision.

```text
durable_revision=17
{"command":"config_flush","durable_revision":17}
```

### `theosctl status`

Shows the daemon instance ID, current revision, protocol version, and
persistence state from the `meta` namespace.

Text mode prints `instance_id=`, `revision=`, `protocol_version=`, and a
pretty-printed `persistence=` object. JSON mode:

```json
{
  "command": "status",
  "instance_id": "…",
  "revision": 17,
  "protocol_version": "1",
  "persistence": {"status":"ok","durable_revision":17,"dirty":false}
}
```

The instance ID changes when the daemon restarts. Clients that need to detect
restarts and recover missed events should compare it.

### `theosctl watch [namespace]`

Prints live `ConfigChanged` events. An optional namespace adds an exact `arg0`
match filter. The match rule is installed before a readiness line is written
to stderr, so scripts can wait for readiness without a sleep.

```sh
theosctl watch config.panel
theosctl watch config.panel --json
```

Text line format:

```text
config.panel 12→13 set changes={"config.panel.height":48} removed=[]
```

JSON line format:

```json
{
  "event": "ConfigChanged",
  "namespace": "config.panel",
  "instance_id": "…",
  "from_revision": 12,
  "to_revision": 13,
  "origin": "set",
  "changes": {"config.panel.height":48},
  "removed": []
}
```

`watch` does not poll and has no retained history. Events missed while the
process was stopped must be recovered with `get`, a snapshot client, or
`SessionSync`. `watch` exits when the bus connection closes.

### `theosctl help [command]`

Shows top-level usage or detailed help for one topic. Valid topics are `get`,
`set`, `reset`, `schema`, `config`, `status`, `watch`, `help`, and `version`.
`theosctl <command> --help` is equivalent for command topics.

### `theosctl version`

Prints `theosctl 0.1.0`. With `--json`, prints:

```json
{"command":"version","version":"0.1.0"}
```

## Value syntax

| Input | Resulting value |
| --- | --- |
| `bool:true`, `bool:false` | Boolean |
| `int:48`, `int:-1` | Signed 64-bit integer |
| `float:1.5` | Finite float |
| `string:top` | String, even if it looks like a number |
| `json:["left","right"]` | Any bounded JSON value except `null` |
| `true`, `false` | Boolean |
| bare integer | Integer |
| bare text containing `.`, `e`, or `E` that parses as a finite float | Float |
| `[ ... ]` or `{ ... }` | Parsed JSON container |
| other bare text | String |

Use explicit prefixes in scripts. They remove ambiguity and make intent
clear. JSON `null` is not a configuration value; absence is represented by
`reset` or by a removed key.

## Paths and namespaces

Paths are dotted and lowercase. Each segment matches `[a-z][a-z0-9_]*`, and
the whole path is limited to 256 bytes. A regular namespace is the first two
segments of a path; for example, `config.panel.height` belongs to
`config.panel`. `meta.*` is a single read-only namespace.

Invalid paths, namespaces, values, and numbers are usage errors and produce
exit code 2. Unknown keys, schema violations, and revision conflicts are
service errors and produce exit code 1.

## Output and exit codes

| Exit code | Meaning |
| --- | --- |
| 0 | Success. |
| 1 | Service or operation failure, such as `UNKNOWN_KEY` or `REVISION_CONFLICT`. |
| 2 | Usage error, including invalid values, bad paths, unknown options, and missing arguments. |

Text errors are written to stderr as:

```text
theosctl: UNKNOWN_KEY: unknown key: config.panel.nope
```

JSON errors are one object on stderr:

```json
{"error":{"code":"UNKNOWN_KEY","message":"unknown key: config.panel.nope"}}
```

Usage errors use code `USAGE`. Stable service codes are listed in
[`user-guide.md`](user-guide.md) and [`architecture.md`](architecture.md).
Scripts should parse JSON output and exit codes, not decorative text.

## Scripting examples

Print just a value for use in a shell variable:

```sh
height=$(theosctl get config.panel.height --json | jq -r '.value')
```

Change a value only if nobody else changed the namespace first:

```sh
revision=$(theosctl get config.panel.height --json | jq -r '.revision')
theosctl set config.panel.height 48 \
  --expected-revision "$revision" --wait-durable --json
```

Wait for panel changes and print a compact record per line:

```sh
theosctl watch config.panel --json 2>/dev/null | jq -c \
  '{revision: .to_revision, changes: .changes, removed: .removed}'
```

## Command coverage boundary

The CLI implements the common operational path. The following public API
operations do not have `theosctl` subcommands:

- `SetMany`
- `GetLayers`
- `Register` and `Unregister`
- direct snapshot retrieval for all namespaces

Use the D-Bus API directly for `SetMany`, `Register`, and `Unregister`. Use
`SessionClient::get_layers` and `SessionClient::snapshot` for layer provenance
and snapshots. See [`use-cases.md`](use-cases.md) for examples of when each
interface is appropriate.
