# Benchmarks

## Write-Path Latency (Benchmark A)

Comparison of rondo `record()` against common alternatives, measuring p50/p99/p999 latency over 10M iterations.

| Method                 | p50 (ns) | p99 (ns) | p999 (ns) | Throughput     |
|------------------------|----------|----------|-----------|----------------|
| rondo `record()`       | ~0       | ~42      | ~84       | ~51M writes/s  |
| atomic `counter.inc()` | ~41      | ~42      | ~84       | ~45M writes/s  |
| `write()` syscall      | ~1500    | ~3291    | ~9041     | ~549K writes/s |
| UDP send (StatsD-like) | ~4583    | ~11917   | ~30334    | ~195K writes/s |

### Analysis

rondo's `record()` is an mmap pointer write — no heap allocation, no syscall. At p99 it matches raw atomic operations and is **78x faster than file write()** and **284x faster than UDP send**.

The p50 of ~0ns means the write often completes below the timer's resolution (~41ns on this hardware). The actual instruction count is minimal: compute slot offset, write 16 bytes (8 timestamp + 8 value) to mmap'd memory.

### Methodology

- Hardware: Apple Silicon (M-series)
- Release build with LTO
- 100K warmup iterations before measurement
- Latency measured per-operation using `Instant::now()`
- Statistics computed from sorted latency array

Run with: `cargo run -p rondo --release --example benchmark_comparison`

## Ephemeral VM Data Capture (Benchmark C)

Comparison of data points captured for short-lived VM workloads.

| VM Lifetime | Embedded (1s) | Scrape (15s) | Scrape (30s) |
|-------------|---------------|--------------|--------------|
| 5 seconds   | 5 (100%)      | 0 (0%)       | 0 (0%)       |
| 10 seconds  | 10 (100%)     | 0 (0%)       | 0 (0%)       |
| 30 seconds  | 30 (100%)     | 2 (6.7%)     | 1 (3.3%)     |
| 45 seconds  | 45 (100%)     | 3 (6.7%)     | 1 (2.2%)     |

### Analysis

For VMs that live less than the scrape interval (5s, 10s), traditional scrape-based monitoring captures **zero data points**. The VM starts, runs, and shuts down between scrapes, losing all telemetry.

Embedded rondo captures **every second** of the VM's lifecycle — startup spike, steady state, and shutdown — because recording happens inline with the VMM's event loop, not via an external poller.

Even for VMs that live longer than the scrape interval (30s, 45s), scrape captures only 3-7% of the data that embedded recording captures.

### Methodology

- Simulated VM lifecycles with configurable duration
- Embedded: 1s recording interval, records every tick
- Scrape: average of best/worst case timing alignment
- No actual VMs — focuses on the mathematical data capture difference

Run with: `cargo run -p rondo --release --example ephemeral_vm_benchmark`

## Resource Overhead at Scale (Benchmark B)

Measured resource usage of 10/50/100 concurrent KVM VMs with embedded rondo metrics on a single host, compared against estimated Prometheus + node-exporter stack overhead.

### Results

| VMs | Success | Peak RSS | Store Disk | Extra Processes | Prom Stack (est.) |
|-----|---------|----------|------------|-----------------|-------------------|
| 10  | 10/10   | 1,072 MB | 11 MB      | 0               | 380 MB            |
| 50  | 50/50   | 5,129 MB | 57 MB      | 0               | 1,500 MB          |
| 100 | 100/100 | 7,123 MB | 114 MB     | 0               | 2,900 MB          |

Rondo store disk usage is consistent at **1.1 MB per VM** (16 series × 3 tiers).

### Prometheus Stack Estimates

Per-VM overhead for traditional monitoring:

- **node-exporter**: ~25 MB RSS per instance
- **Prometheus server**: ~100 MB base + ~3 MB per scrape target
- **Network**: ~50 kB per scrape × N targets / 15s interval

| VMs | node-exporters | Prometheus | Total est. |
|-----|---------------|------------|------------|
| 10  | 250 MB        | 130 MB     | 380 MB     |
| 50  | 1,250 MB      | 250 MB     | 1,500 MB   |
| 100 | 2,500 MB      | 400 MB     | 2,900 MB   |

### Analysis

Embedded rondo eliminates the per-VM node-exporter process entirely. Each VMM writes metrics directly to mmap'd slab files — the monitoring overhead is the store's mmap region (~1.1 MB disk per VM for 16 series × 3 tiers). No separate exporter process, no network scrape traffic, no Prometheus server scaling with target count.

At 100 VMs, the traditional Prometheus stack would add **101 extra processes** and an estimated **2.9 GB of additional RSS** purely for monitoring. Rondo adds **zero processes** and **zero network overhead** — metrics recording is embedded in the VMM's existing event loop.

Peak RSS includes KVM guest memory pages faulted in by the hypervisor (128 MiB allocated per VM, ~71-107 MB faulted in depending on workload). This memory is inherent to running the VM regardless of monitoring approach.

### Methodology

- Hardware: 8 vCPU, 15.6 GB RAM, Linux 6.12 (Debian 13)
- `scripts/benchmark_scale.sh` spawns N concurrent `rondo-demo-vmm` instances
- Staggered launch: 100ms per VM + 500ms every 10th to avoid KVM I/O storms
- Resource sampling via `/proc/PID/status` (VmRSS) every 2 seconds
- Each VMM runs a 15-second guest workload (4-phase: CPU burst, idle, I/O, mixed)
- All 100 VMs booted, ran workload, and shut down within 44 seconds
- Prometheus estimates based on published node-exporter and Prometheus resource profiles

Run with: `just vmm-bench-scale`

## Scale Benchmark with Remote-Write

The scale benchmark can push metrics to Prometheus via remote-write, making results visible in the Grafana scale dashboard (`Rondo Scale Benchmark`). Each VMM instance gets an `--external-labels instance=vmm_N` flag so all series are distinguishable.

```bash
just vmm-bench-scale-remote-write
```

This runs 10/50/100 concurrent VMMs with `--remote-write` pointed at the external Prometheus. The Grafana dashboard shows per-instance uptime, RSS, FDs, and aggregate vCPU exit patterns.

## Criterion Microbenchmarks

Detailed criterion benchmarks for the `record()` hot path:

```text
cargo bench -p rondo -- record
```

Benchmark groups:

- `record/single_series` — Single series write latency
- `record/series_count/{1,10,30,100}` — Scaling with series count
- `record_batch/series_count/{1,10,30,100}` — Batch write performance
- `record/30_series_throughput` — Realistic VMM workload throughput

### Write-path floor

The cost of `record()` when nothing else is in the way, from these
benchmarks. Each entry is a change that moved it, so a later regression can
be told from a known one. The benchmarks start a new slot on every
iteration, which is the worst case for a write.

| Date | Change | `record`, 1 series | `record`, 30 series | `record_batch`, 30 series |
| ---- | ------ | ------------------ | ------------------- | ------------------------- |
| 2026-12-31 | Baseline (`main` at `d197575`) | 6.4 ns | 6.1 ns each | 494 ns |
| 2026-12-31 | Clear a reused slot before writing to it | 8.5 ns | 9.1 ns each | 515 ns |
| 2026-12-31 | Write sequence on every write (slab format 2) | 8.9 ns | 8.9 ns each | 506 ns |
| 2027-01-01 | Data region aligned, timestamps and values stored as atomics (slab format 2) | 8.6 ns | 8.7 ns each | 512 ns |
| 2027-01-01 | Pending slot stored before every write; writes go through `SlotWriter` | 8.9 ns | 8.9 ns each | 537 ns |
| 2027-01-01 | Handles checked against the series index; batches checked whole before writing | 9.2 ns | 9.3 ns each | 576 ns |
| 2027-01-02 | A write refused while another is open; store order pinned with compiler fences | 9.1 ns | 9.2 ns each | 581 ns |
| 2027-01-02 | Newest interval kept by the ring; a write older than the lap refused | 9.3 ns | 9.2 ns each | 578 ns |
| 2027-01-02 | Batch retention checked for every schema first; groups in a `BTreeMap` | 9.0 ns | 9.2 ns each | 357 ns |
| 2027-01-02 | Retention high-water mark stored after each commit that raises it | 10.6 ns | 9.7 ns each | 355 ns |

Measured on x86_64 Linux 6.18, Rust 1.101, with
`cargo bench -p rondo --bench record -- --warm-up-time 1 --measurement-time 3`.

**2026-12-31, clearing a reused slot.** Before this change a series that
stopped being written came back one lap of the ring later, with its old
values under new timestamps. The first write to a slot in a new interval
now resets the slot's series columns. The floor rose by about 3 ns a
`record()` call and about 4% for `record_batch`, and that was accepted as
the price of correct data. The 4% is the clearing. The 3 ns is paid even by
calls that skip the clearing, and its cause was not found; see
[INV-0001](investigation/0001-reading-a-rondo-store-from-a-second-process.md),
finding 4.

**2026-12-31, the write sequence.** Every write now stores a sequence
number to the slab header before and after it, so that a reader in another
process can tell a slot is being changed. Measured against the run just
before it (9.0 ns, 9.0 ns each, 497 ns), every figure moved by less than
2.5% in one direction or the other, which is this benchmark's run-to-run
noise: the two rows above were taken a few hours apart and differ by as
much with no change between them. The floor did not rise. Measured on
x86_64 only; see INV-0001, finding 3.

**2027-01-01, aligned data and atomic stores.** The series directory is
padded so that the data region starts on an 8-byte boundary, and every
timestamp and value is stored with a relaxed atomic store instead of a
plain one (INV-0002). Two full runs against the same baseline: `record`
of several series came out 5% to 9% faster both times, `record_batch`
within 2.5% either way. The 1-series `record` benchmark read 13.1 ns in
one run and 8.5, 9.7 and 8.6 ns in three others with no change between
them, so that one figure is not steady enough to carry a conclusion. The
floor did not rise. Part of the gain may be the layout: the benchmark's
1-series store has `max_series` 11, which put every value 4 bytes off an
8-byte boundary before this change.

**2027-01-01, the pending slot.** Every write stores the slot it is about
to change in the header before it makes the write sequence odd, so that a
write cut short by the process ending can be undone (INV-0001, finding 7).
Against a baseline taken the same day on the same host at the commit before
(8.5 ns, 8.6 ns each, 520 ns), two runs gave 8.9 and 8.9 ns, 8.9 ns each
both times, and 535 and 540 ns: about 0.3 ns a `record()` call, and 3% on
a batch of 30. One more store to a header line that is already being
written.

**2027-01-01, checked handles.** `record()` and `record_batch()` refuse a
handle that is not in the series index, and a batch is checked as a whole
(timestamp, every handle, every value) before any of it is written
(INV-0001, finding 10). Two runs: 9.0 and 9.3 ns, 9.3 ns each both times,
581 and 571 ns. About 0.4 ns a `record()` call, and about 1.2 ns per entry
of a batch, which is a second pass over the entries. It is the price of a
safe call that cannot store outside a slab.

Taken together, a `record()` of one series went from 6.4 ns on `main` to
about 9.2 ns, and a batch of 30 from 494 ns to about 576 ns.

This does not change the p99 figures of Benchmark A, which are bounded by
the timer's resolution (about 41 ns).

**2027-01-02, the open-write check and the newest interval.** Two changes
to what a write does before it stores anything. `begin_write` tests the
sequence for an open write in every build (one branch on a field the
writer holds), and two `compiler_fence`s pin the order of the pending-slot,
odd and even stores (no instruction). The ring compares the write's
interval with the newest row's, which it keeps in memory, where it used to
load the cursor from the slab. Two runs of each: 9.0 and 9.2 ns, then 9.6
and 8.9 ns for one series; 280 and 273 ns, then 275 and 276 ns for 30
series; 578 and 584 ns, then 574 and 583 ns for a batch of 30. The runs
overlap the row before them, so neither change is one this benchmark can
tell from noise.

**2027-01-02, the batch preflight.** `Store::record_batch` asks the ring of
every entry whether it still retains the timestamp before it writes to
any, which is one division and two compares an entry. It also groups the
entries by schema in a `BTreeMap` where it used a `HashMap`, so that
schemas are written in the same order every time. The second change is
the one that shows: a batch of 30 went from 574 and 583 ns to 354 and
359 ns, and a batch of 100 from about 1.7 µs to 0.97 and 0.99 µs, because
a one-key `BTreeMap` does not hash. `record` is not touched: 8.7 and
9.2 ns, 276 ns for 30 series.

**2027-01-02, the retention mark.** A commit whose timestamp is later than
any before it stores that timestamp in the slab header after it
publishes, so that rows which expired stay expired if the newest row is
later lost to an interrupted write. That is one compare on every commit
and one more store, to the header's cache line, on every commit that is
the newest so far. These benchmarks advance the timestamp by one interval
on every write, so every write pays for the store: it is the worst case.
`record` went from 8.7 and 9.2 ns to 11.0 and 10.2 ns, and 30 series from
276 ns to 290 and 292 ns, about 0.5 ns each. A batch stores the mark once
however many entries it has, and does not show it: 340 and 370 ns for 30.
A writer that records several series at one timestamp with `record` pays
for the store on the first of them only.
