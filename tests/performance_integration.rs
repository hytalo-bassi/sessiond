//! Repeatable, private-bus measurements for architecture §17.
//!
//! These tests intentionally measure the whole in-process service through the
//! public client API. They use generous guardrails rather than timing-sensitive
//! targets: the recorded numbers are the evidence, and the guardrails only
//! catch gross regressions such as idle polling or unbounded memory growth.

mod common;

use std::fs;
use std::thread;
use std::time::{Duration, Instant};

use common::{TestService, durable_options, register_panel};
use theos_sessiond::Value;
use theos_sessiond::dbus::WireMap;

/// Number of snapshots in one latency sample.
const SNAPSHOT_SAMPLES: usize = 200;
/// Number of non-durable mutations in one latency sample.
const MUTATION_SAMPLES: usize = 100;
/// Number of durable mutations in one persistence sample.
const PERSISTENCE_SAMPLES: usize = 40;
/// Number of distinct custom keys used to make snapshots representative.
const SNAPSHOT_KEYS: usize = 64;
/// Idle observation window long enough to expose polling loops.
const IDLE_WINDOW: Duration = Duration::from_secs(2);
/// Combined process memory budget from the repository policy.
const MAX_IDLE_RSS_KB: u64 = 300 * 1024;
/// Gross-regression guardrail; the architecture target is 10 ms.
const MAX_SNAPSHOT_P95: Duration = Duration::from_millis(100);
/// Gross-regression guardrail for an in-process mutation reply.
const MAX_MUTATION_P95: Duration = Duration::from_millis(100);
/// Gross-regression guardrail for one durable write.
const MAX_PERSISTENCE_P95: Duration = Duration::from_millis(500);
/// Includes private bus startup, so it is deliberately generous.
const MAX_STARTUP: Duration = Duration::from_secs(5);

#[test]
fn service_meets_idle_and_latency_guardrails() {
    let startup_started = Instant::now();
    let service = TestService::start();
    let startup_ms = elapsed_ms(startup_started.elapsed());
    zbus::block_on(register_panel(&service.connection));
    let client = service.client();

    zbus::block_on(async {
        for index in 0..SNAPSHOT_KEYS {
            client
                .set(
                    &format!("config.panel.custom_{index}"),
                    &Value::String(format!("value-{index}")),
                    &WireMap::new(),
                )
                .await
                .expect("custom key is set");
        }
        client.flush().await.expect("fixture is durable");
    });

    let snapshot = measure_snapshots(&service);
    let mutation = measure_mutations(&service);
    let persistence = measure_persistence(&service, mutation.median_us);
    let idle = measure_idle(&service);

    println!("PERF startup_ms={startup_ms}");
    println!(
        "PERF snapshot_samples={} snapshot_keys={} snapshot_median_us={} snapshot_p95_us={} snapshot_max_us={}",
        snapshot.samples, snapshot.keys, snapshot.median_us, snapshot.p95_us, snapshot.max_us
    );
    println!(
        "PERF mutation_samples={} mutation_median_us={} mutation_p95_us={}",
        mutation.samples, mutation.median_us, mutation.p95_us
    );
    println!(
        "PERF persistence_samples={} persistence_median_us={} persistence_p95_us={} durable_overhead_pct={}",
        persistence.samples, persistence.median_us, persistence.p95_us, persistence.overhead_pct
    );
    println!(
        "PERF idle_cpu_pct={:.3} idle_rss_kb={} idle_writes={}",
        idle.cpu_pct, idle.rss_kb, idle.writes
    );

    assert!(snapshot.p95_us <= MAX_SNAPSHOT_P95.as_micros() as u64);
    assert!(mutation.p95_us <= MAX_MUTATION_P95.as_micros() as u64);
    assert!(persistence.p95_us <= MAX_PERSISTENCE_P95.as_micros() as u64);
    assert!(Duration::from_millis(startup_ms) <= MAX_STARTUP);
    assert!(idle.cpu_pct <= 5.0, "idle CPU must stay near zero");
    assert!(idle.rss_kb <= MAX_IDLE_RSS_KB, "idle RSS must stay bounded");
    assert_eq!(idle.writes, 0, "idle daemon must not write files");
    assert!(snapshot.keys >= SNAPSHOT_KEYS);
}

struct Latency {
    samples: usize,
    median_us: u64,
    p95_us: u64,
    max_us: u64,
    keys: usize,
}

struct PersistenceLatency {
    samples: usize,
    median_us: u64,
    p95_us: u64,
    overhead_pct: u64,
}

struct Idle {
    cpu_pct: f64,
    rss_kb: u64,
    writes: usize,
}

fn measure_snapshots(service: &TestService) -> Latency {
    let client = service.client();
    let mut durations = Vec::with_capacity(SNAPSHOT_SAMPLES);
    let mut keys = 0;
    for _ in 0..10 {
        zbus::block_on(client.snapshot(&[])).expect("warmup snapshot succeeds");
    }
    for _ in 0..SNAPSHOT_SAMPLES {
        let started = Instant::now();
        let snapshot = zbus::block_on(client.snapshot(&[])).expect("snapshot succeeds");
        durations.push(started.elapsed().as_micros() as u64);
        keys = snapshot.data.len();
    }
    summarize(durations, keys)
}

fn measure_mutations(service: &TestService) -> Latency {
    let client = service.client();
    let mut durations = Vec::with_capacity(MUTATION_SAMPLES);
    for index in 0..MUTATION_SAMPLES {
        let height = 40 + (index % 2) as i64;
        let started = Instant::now();
        zbus::block_on(client.set(
            "config.panel.height",
            &Value::Integer(height),
            &WireMap::new(),
        ))
        .expect("mutation succeeds");
        durations.push(started.elapsed().as_micros() as u64);
    }
    zbus::block_on(client.flush()).expect("mutations become durable");
    summarize(durations, 1)
}

fn measure_persistence(service: &TestService, applied_median_us: u64) -> PersistenceLatency {
    let client = service.client();
    let mut durations = Vec::with_capacity(PERSISTENCE_SAMPLES);
    for index in 0..PERSISTENCE_SAMPLES {
        let height = 60 + (index % 2) as i64;
        let started = Instant::now();
        zbus::block_on(client.set(
            "config.panel.height",
            &Value::Integer(height),
            &durable_options(),
        ))
        .expect("durable mutation succeeds");
        durations.push(started.elapsed().as_micros() as u64);
    }
    let summary = summarize(durations, 1);
    let overhead_pct = ((summary.median_us.saturating_sub(applied_median_us)) * 100)
        .checked_div(applied_median_us)
        .unwrap_or(0);
    PersistenceLatency {
        samples: summary.samples,
        median_us: summary.median_us,
        p95_us: summary.p95_us,
        overhead_pct,
    }
}

fn measure_idle(service: &TestService) -> Idle {
    let overrides = service.paths().overrides();
    zbus::block_on(service.client().flush()).expect("state is durable before idle");
    let before_ticks = process_cpu_ticks();
    let before_writes = fs::metadata(&overrides)
        .and_then(|metadata| metadata.modified())
        .ok();
    thread::sleep(IDLE_WINDOW);
    let after_ticks = process_cpu_ticks();
    let after_writes = fs::metadata(&overrides)
        .and_then(|metadata| metadata.modified())
        .ok();
    let ticks = after_ticks.saturating_sub(before_ticks);
    let clock_ticks = unsafe { libc::sysconf(libc::_SC_CLK_TCK) }.max(1) as f64;
    let cpu_pct = 100.0 * ticks as f64 / clock_ticks / IDLE_WINDOW.as_secs_f64();
    Idle {
        cpu_pct,
        rss_kb: process_rss_kb(),
        writes: usize::from(before_writes.is_some() && before_writes != after_writes),
    }
}

fn summarize(mut durations: Vec<u64>, keys: usize) -> Latency {
    durations.sort_unstable();
    let samples = durations.len();
    let median = durations[samples / 2];
    let p95 = durations[((samples * 95).div_ceil(100)).min(samples - 1)];
    Latency {
        samples,
        median_us: median,
        p95_us: p95,
        max_us: durations[samples - 1],
        keys,
    }
}

fn process_cpu_ticks() -> u64 {
    let stat = fs::read_to_string("/proc/self/stat").expect("/proc/self/stat is readable");
    let fields = stat
        .rsplit_once(')')
        .expect("process stat has a comm field")
        .1
        .split_whitespace()
        .collect::<Vec<_>>();
    fields[11].parse::<u64>().expect("utime is numeric")
        + fields[12].parse::<u64>().expect("stime is numeric")
}

fn process_rss_kb() -> u64 {
    fs::read_to_string("/proc/self/status")
        .expect("/proc/self/status is readable")
        .lines()
        .find_map(|line| line.strip_prefix("VmRSS:"))
        .and_then(|value| value.split_whitespace().next())
        .and_then(|value| value.parse().ok())
        .expect("VmRSS is numeric")
}

fn elapsed_ms(duration: Duration) -> u64 {
    duration.as_millis() as u64
}
