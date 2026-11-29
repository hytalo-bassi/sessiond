# Hardening and performance measurements

This document records the Phase 8 baseline, the optimization made from that
evidence, and the resulting measurements. The authoritative targets are
architecture §17; the measurement source is
`sessiond/tests/performance_integration.rs`.

## Method

The harness starts a private `dbus-daemon`, starts the service in-process, and
registers the standard panel schema with 64 custom string keys. It then measures
through the public `SessionClient` API:

- 200 full snapshots after 10 warmups.
- 100 non-durable `Set` replies.
- 40 `Set` replies with `wait_durable=true`, which forces one flush each.
- CPU ticks from `/proc/self/stat` and RSS from `/proc/self/status` over a 2 s
  idle window with no clients issuing requests.
- `overrides.json` modification time before and after that idle window.
- Total time to start the private bus and service.

These are debug-build, in-process measurements on one machine. They are not
release-build benchmarks and are not guarantees. The test's assertions are
deliberately loose gross-regression guardrails; the recorded numbers are the
evidence used for decisions.

## Baseline before optimization

`GetSnapshot` rebuilt the effective configuration and converted every value on
every call. Measured on 2026-11-28:

| Metric | Baseline |
| --- | --- |
| Startup, including private bus | 4163 ms |
| Snapshot median / p95 / max | 2959 / 6060 / 7282 µs |
| Non-durable mutation median / p95 | 2550 / 3576 µs |
| Durable mutation median / p95 | 3498 / 5480 µs |
| Durable overhead vs applied median | 37% |
| Idle CPU over 2 s | 0.000% |
| Idle process RSS | 13,288 kB |
| Idle writes | 0 |

The snapshot path was the only measured operation with an architecture-specific
requirement that was not met: architecture §15.5 requires repeated unchanged
snapshots to avoid repeated serialization. At 72 keys it was already within the
10 ms typical target, but the repeated serialization work was avoidable and measurable.

## Optimization

`Worker` now owns a `SnapshotCache` containing wire-form fragments for known
namespaces. A snapshot builds only missing fragments, then assembles the
selected fragments and freshly computed meta values. Value changes invalidate
the namespaces named by their events; reloads and structural changes clear the
cache. Unknown namespace filters are ignored and never cached, so client input
cannot grow the cache. The assembled snapshot still passes the 1 MiB bound.

No other speculative optimization was made. Mutation and durable-write latency
were dominated by debug-build IPC and filesystem work; they showed no
architecture violation and were left alone.

## Result after optimization

Measured on 2026-11-28 with the same harness:

| Metric | After cache | Change |
| --- | --- | --- |
| Startup, including private bus | 3242 ms | not attributable to the cache; bus startup dominates |
| Snapshot median / p95 / max | 2216 / 2763 / 3311 µs | median −25%, p95 −54%, max −55% |
| Non-durable mutation median / p95 | 2461 / 3019 µs | within run-to-run variation |
| Durable mutation median / p95 | 3249 / 3634 µs | dominated by filesystem durability |
| Durable overhead vs applied median | 32% | run-to-run variation |
| Idle CPU over 2 s | 0.000% | unchanged |
| Idle process RSS | 13,396 kB | unchanged within measurement noise |
| Idle writes | 0 | unchanged |

The snapshot p95 fell from 6060 µs to 2763 µs. The cache adds a bounded second
wire representation of served values; process RSS did not show a material
increase. This trade-off is intentional and bounded by the existing 1 MiB
snapshot limit and the 128-namespace registry limit.

## Hardening coverage

Failure scenario and resource-limit tests are part of the normal suite:

- Persistence failure keeps mutations applied, marks state dirty, retries with
  backoff, and does not claim durability.
- Invalid reload preserves the active revision and emits `ConfigReloadFailed`.
- Watcher failure is reported once, retried, and reconciled on recovery.
- Malformed YAML, oversized files, excessive nesting, duplicate keys, anchors,
  aliases, and custom tags are rejected.
- The worker command queue rejects requests beyond its bound with
  `RATE_LIMITED`.
- Oversized snapshot namespace filters are rejected before reaching the worker.
- The snapshot cache ignores unknown namespaces and invalidates known ones.

Per-client token-bucket rate limiting remains outside the implemented scope.
The service enforces global bounded queues and payload limits instead, which is
documented in `README.md`.
