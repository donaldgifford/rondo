# Benchmark Readiness Plan

## Context

The VMM demo runs end-to-end but `rondo-cli query` returns 0 points (the `--range` always computes relative to wall-clock time, missing the store data). The workload is hardcoded at ~18s but we need 15/30/45s variants for Benchmark C (ephemeral VM data capture). Scale benchmarking (Benchmark B) needs investigation and the remote box has Prometheus + Grafana available for integration testing.

## Changes

### 1. Fix CLI `--range all` support ✅

**File:** `rondo-cli/src/main.rs`

- Added `"all"` as special value in `parse_duration()` — returns `u64::MAX`
- When range is `u64::MAX`, set `start_ns = 0` and `end_ns = u64::MAX`
- Also added label-filtered queries: `name{key=value,...}` syntax
- Also fixed `reconstruct_schemas()` to handle `#[serde(flatten)]` metadata format

### 2. Make guest workload duration tunable via kernel cmdline ✅

**Files:**

- `rondo-demo-vmm/guest/workload.sh` — accepts `$WORKLOAD_DURATION` env var, default 18s, distributes phases proportionally
- `rondo-demo-vmm/guest/init` — parses `/proc/cmdline` for `workload_duration=N`, exports as env var

**Duration distribution** (proportional to current 18s = 5+3+5+5):

- Phase 1 (CPU burst): 28% of total
- Phase 2 (idle): 17% of total
- Phase 3 (I/O sim): 28% of total
- Phase 4 (mixed): 28% of total

### 3. Add Makefile benchmark targets ✅

**File:** `Makefile`

- `vmm-bench-15` — 15-second VM lifecycle benchmark
- `vmm-bench-30` — 30-second VM lifecycle benchmark
- `vmm-bench-45` — 45-second VM lifecycle benchmark
- `vmm-bench-capture` — runs all three and reports capture rates

### 4. Update `vmm-demo` target ✅

**File:** `Makefile`

Updated to use `--range all` and label-filtered queries.

### 5. Scale benchmark (Benchmark B) ✅

**File:** `scripts/benchmark_scale.sh`

**Approach:** Shell script orchestration on the remote Linux box (10.10.11.33).

**What it does:**

1. Pre-flight checks: verifies KVM, kernel, initramfs, VMM binary
2. For each count (10, 50, 100): spawns N concurrent `rondo-demo-vmm` instances
3. Each VMM gets a unique `--metrics-store` dir and `--api-port`
4. Background sampler reads `/proc/PID/status` (VmRSS) and `/proc/PID/stat` (CPU ticks) every 2s
5. After VMMs exit (workload completes), analyzes peak RSS, CPU time, FD count
6. Estimates Prometheus + node-exporter stack overhead for comparison:
   - 25 MB RSS per node-exporter instance
   - 100 MB base + 3 MB per target for Prometheus server
   - 50 kB network per scrape at 15s interval
7. Outputs comparison table with memory ratio

**Make target:** `make vmm-bench-scale` (syncs source, builds release, runs script)

**Resolved design decisions:**

- Shell script (not Rust harness) — simpler for process management and `/proc` access
- Staggered starts (100ms per VM + 500ms every 10th) to avoid KVM thundering herd
- Estimated Prometheus comparison (not running actual exporters) — avoids infra complexity
- 15s workload duration per VM keeps total benchmark tractable
- Trap handler (EXIT/INT/TERM/HUP) ensures cleanup on interrupt or SSH disconnect

**Verified results (8 vCPU, 15.6 GB RAM, Linux 6.12):**

| VMs | Success | Peak RSS | Store Disk | Prom Stack (est.) |
|-----|---------|----------|------------|-------------------|
| 10  | 10/10   | 1,072 MB | 11 MB      | 380 MB            |
| 50  | 50/50   | 5,129 MB | 57 MB      | 1,500 MB          |
| 100 | 100/100 | 7,123 MB | 114 MB     | 2,900 MB          |

Store disk: consistent 1.1 MB per VM. Zero extra processes for monitoring.

**Grafana dashboard (task 5.4): ✅ Complete**

- Wired `remote_write::push()` into VMM via dedicated export thread (separate from maintenance loop)
- `--remote-write <URL>` CLI flag enables periodic drain (every 10s) → push to Prometheus
- Export cursor persisted to `cursor_prometheus.json` for incremental, at-most-once delivery
- `make vmm-demo-remote-write` runs 45s workload with remote-write to `https://prometheus.fartlab.dev`
- Grafana dashboard deployed via grafana-operator CRD (`deploy/k8s/grafana-dashboard.yaml`)
- Dashboard JSON source of truth: `deploy/grafana/rondo-vmm-dashboard.json`
- See `deploy/README.md` for full pipeline documentation

## Verified Results

| Benchmark | Duration | Data Points | Notes |
|-----------|----------|-------------|-------|
| vmm-bench-15 | 15s workload | 19 points | ~2s boot + 15s workload + 2s post-boot overhead |
| vmm-bench-45 | 45s workload | 26 points | ~2s boot + 45s workload, maintenance thread at 1Hz |

**Key finding**: The `vmm_uptime_seconds` series (recorded by the 1Hz maintenance thread) is the most reliable metric for data capture counting. The `vcpu_exits_total` counter overwrites the same slot value (1.0) rather than accumulating, yielding fewer distinct data points. A future improvement would be to accumulate exit counts per second-slot rather than overwriting.

## Files modified

- `rondo-cli/src/main.rs` — `--range all` support, label-filtered queries, metadata fix
- `rondo-demo-vmm/guest/workload.sh` — tunable duration
- `rondo-demo-vmm/guest/init` — parse cmdline for workload_duration
- `Makefile` — benchmark targets, fix vmm-demo query
- `docs/IMPLEMENTATION.md` — scale benchmark notes + reference this doc
- `CLAUDE.md` — new targets + Prometheus/Grafana note

### 6. Scale benchmark with remote-write + external labels ✅

Enables the scale benchmark to push metrics to the external Prometheus so results are visible in Grafana.

**Problem solved:** Without instance labels, 100 VMMs pushing the same metric names collide in Prometheus. Added `--external-labels` to the VMM CLI so each instance gets a unique `instance=vmm_N` label.

**Rust changes:**

- `rondo/src/remote_write.rs` — `push()`, `build_write_request()`, `encode()`, `build_labels()` all accept `external_labels: &[(String, String)]` parameter
- `rondo-demo-vmm/src/main.rs` — `--external-labels key=value,key=value` CLI arg, parsed and threaded through
- `rondo-demo-vmm/src/vmm.rs` — `external_labels` field on `VmmConfig` and `Vmm`, passed to export thread
- `rondo-demo-vmm/src/vcpu.rs` — `export_loop()` accepts and forwards external labels to `push()`

**Benchmark script changes:**

- `scripts/benchmark_scale.sh` — new `--remote-write URL` flag; when set, appends `--remote-write` and `--external-labels instance=vmm_$i` to each VMM launch

**Grafana scale dashboard:**

- `deploy/grafana/rondo-scale-dashboard.json` — 7 panels: Active VMs (stat), Total RSS (stat), Total FDs (stat), Uptime by Instance, RSS by Instance, vCPU Exits aggregate, Avg Exit Duration
- `deploy/k8s/grafana-scale-dashboard.yaml` — GrafanaDashboard CR
- `deploy/k8s/rondo-scale-dashboard-configmap.yaml` — ConfigMap wrapping the JSON

**Make target:**

- `make vmm-bench-scale-remote-write` — scale benchmark with remote-write to Prometheus

## Verification ✅

1. `make vmm-demo` — shows data points in post-run query ✅
2. `make vmm-bench-45` — guest runs 45s workload, store captures 26 data points ✅
3. `rondo-cli query vmm_metrics 'vcpu_exits_total{reason=io}' --range all` — returns recorded points ✅
4. `make vmm-clippy` and `make vmm-test` — all clean (138 tests pass) ✅
5. `cargo nextest run --workspace` — 139 tests pass (includes new external labels test) ✅
6. `cargo clippy --workspace --all-targets -- -D warnings` — no warnings ✅
