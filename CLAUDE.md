# CLAUDE.md

This file provides guidance to Claude Code (claude.ai/code) when working with code in this repository.

## Project Overview

Rondo is an embedded round-robin time-series storage engine written in Rust. It targets VMMs, dataplanes, and performance-critical systems — think rrdtool's storage philosophy with a modern dimensional data model. The project is in early development.

## Build & Development Commands

Tools (Rust, just, nextest, cargo-deny, taplo, the linters, git-cliff) are pinned in `mise.toml`: `mise trust && mise install`. Tasks run through [just](https://just.systems/); `just` with no arguments lists every recipe. There is no Makefile.

```bash
just build                # cargo build --workspace
just test                 # cargo nextest run --workspace --all-features
just test record          # args go to nextest: tests whose name contains "record"
just crate=rondo test     # narrow any recipe to one crate
just test-release         # the same in a release build (debug assertions off)
just test-doc             # doctests (nextest does not run them)
just miri                 # slab code over plain memory under Miri (installs its pinned nightly)
just fmt                  # rustfmt and taplo, in place
just clippy               # clippy, warnings as errors (all features, then rondo with none)
just deny                 # cargo deny check
just lint                 # clippy, deny, yamllint, actionlint, markdownlint, shellcheck
just doc                  # rustdoc, warnings as errors
just check                # pre-commit gate: fmt-check, clippy, test
just ci                   # everything CI runs. Run it before opening a PR
just msrv                 # cargo check on the minimum supported Rust version
just bench record         # criterion benchmarks
just coverage             # lcov.info via cargo-llvm-cov
just changelog            # preview unreleased changelog entries
just changelog-write      # regenerate CHANGELOG.md (CI fails a PR whose CHANGELOG.md is stale)
```

Under mise, `cargo` is the toolchain pinned in `mise.toml` (the development toolchain). The minimum supported Rust version is separate: `rust-version` in the root `Cargo.toml`.

## Workspace Structure

Cargo workspace (resolver v3, which keeps `cargo update` within the MSRV) with three crates under the repository root:

- **`rondo/`** — Core library crate. All storage engine logic lives here.
- **`rondo-cli/`** — CLI tool for interacting with rondo stores.
- **`rondo-demo-vmm/`** — Minimal KVM demo VMM with embedded rondo metrics. Linux only, `publish = false`.

Every crate inherits `edition`, `rust-version`, `license` and `repository` from `[workspace.package]` and has `[lints] workspace = true`; a new crate must do both.

### Workspace Dependencies

Shared dependencies are declared in `[workspace.dependencies]` in the root `Cargo.toml` and inherited with `{ workspace = true }`. Do not declare one there that no crate uses (cargo warns, and clippy runs with `-D warnings`). The rust-vmm crates are declared in `rondo-demo-vmm/Cargo.toml`; `vm-memory` is pinned to the exact version `linux-loader` accepts (see the comment there).

## Architecture (Planned)

The storage engine is built around these core abstractions (see `docs/MVP.md` for full spec):

- **Store** — Top-level handle; opens a directory, owns schemas and series
- **StoreReader** — Read-only handle for a process that does not own the store (`reader.rs`); maps slabs read-only, takes schemas from `meta.json`, has no write methods
- **Schema** — Defines retention tiers and consolidation functions for a class of metrics
- **Series** — Individual time-series identified by name + dimensional labels (e.g., `vcpu_steal_ns{instance="vm-abc", vcpu="0"}`)
- **Slab** — Memory-mapped file backing a tier; fixed-size ring buffer with columnar layout
- **Tier** — Resolution level within a schema (e.g., 1s/10m, 10s/6h, 5m/7d)

**Key design constraints:**

- One writer per store, enforced by a lock on `.rondo.lock` (`lease.rs`, `WriterLease`) taken before anything in the directory is opened or created; no locking on the hot path. `Slab::create` and `Slab::open` take the lease
- Readers in other processes are kept consistent by the slab's write sequence (`write_seq`, a seqlock): every change to a slot goes through the `SlotWriter` that `Slab::begin_write` returns, and is published by `commit`. A new write path must do the same, and must check its whole request before it calls `begin_write`
- Every access to a shared slab field is an atomic access of the field's own width. A reader's mapping is read-only: load from it with `load_u32`/`load_u64` (relaxed atomic loads, the one atomic operation documented as valid on read-only memory), never with `from_ptr`, a store, a non-relaxed ordering, a plain or volatile read, or any other reference. Only the writer stores (`docs/storage-format.md`, "How the bytes are accessed")
- Every index that reaches a slab (slot, column, series ID, cursor, count) is checked in release builds inside the safe API; `debug_assert!` alone is not a bounds check
- A change to slab access code gets a test in `rondo/src/pure_buffer.rs`, which is what `just miri` runs
- A change to the write path gets a row in "Write-path floor" in `docs/benchmarks.md`
- Zero heap allocation on the `record()` write path
- No background threads — caller drives all maintenance via `consolidate()`
- Fixed, bounded storage size determined by schema configuration

## Coding Standards

- **Edition**: Rust 2024. MSRV 1.100, matching naos (`rust-version` in the root `Cargo.toml`; CI checks it on every PR, and consumers such as naos depend on it, so do not use newer std APIs or raise it casually). Development toolchain: 1.101 (`mise.toml`)
- **Line width**: 100 characters (rustfmt.toml)
- **Unsafe**: All unsafe blocks must have `// SAFETY:` comments (`undocumented_unsafe_blocks = "deny"`). Unsafe ops in unsafe fns are denied.
- **Docs**: `missing_docs` is warned — all public items need doc comments
- **Clippy**: Correctness lints are denied. Performance lints are warned (this is a perf-critical project). Lint groups use `priority = -1` so individual lint overrides take precedence. See `Cargo.toml` `[workspace.lints]` for the full policy.
- **Dependencies**: Must be MIT/Apache-2.0/BSD compatible — no copyleft (cargo-deny enforces this via `deny.toml`). No unknown registries or git sources.

## CI

GitHub Actions workflows in `.github/workflows/`. They install tools with mise and run the same just recipes as `just ci`:

- **ci.yml** — PR labeler, fmt (rustfmt + taplo), clippy, rustdoc, cargo-deny, repo linters, nextest (debug and release), doctests, Miri (its own pinned nightly, `miri_toolchain` in the `justfile`), tests on a native ARM64 runner, coverage (llvm-cov → codecov), MSRV check, benchmarks (main only)
- **changelog.yml** — fails a PR whose `CHANGELOG.md` differs from `git-cliff -o CHANGELOG.md`
- **changelog-regen.yml** — regenerates `CHANGELOG.md` on main
- **pr-labels.yml** — requires exactly one of `major`, `minor`, `patch`, `dont-release` on a PR
- **trufflehog.yml** — secret scanning
- **audit.yml** — Weekly security audit + on Cargo.toml/lock changes
- **release.yml** — On `v*` tags: publishes to crates.io (`scripts/publish-crates.sh`), then creates the GitHub release with git-cliff notes

Renovate (`renovate.json5`) proposes dependency and tool updates.

## Git Conventions

- Conventional commits: `feat(scope):`, `fix(scope):`, `perf(scope):`, `test(scope):`, `docs:`, `ci:`, `chore:`, `refactor:`
- Scopes: `store`, `slab`, `ring`, `series`, `schema`, `consolidate`, `query`, `export`, `cli`, `fc-agent`, `vmm`
- Trunk-based development on `main`
- Dual license: MIT OR Apache-2.0 (`LICENSE-MIT`, `LICENSE-APACHE`)

## Demo VMM Development

The demo VMM (`rondo-demo-vmm`) requires Linux and `/dev/kvm`.

**On a Linux host with KVM, run it locally:**

```bash
just guest                        # link the host kernel, build a busybox initramfs (guest/out/)
just demo                         # guest + boot it under KVM + show the metrics store
just demo --disk vmm_disk.img     # extra args go to the VMM
```

`guest/build.sh` finds the host kernel, its virtio modules and a static busybox on Debian/Ubuntu (`/boot/vmlinuz-*`, `busybox-static`) and on NixOS (`/run/current-system/kernel`, `pkgsStatic.busybox` built with nix). Set `KERNEL`, `BUSYBOX` or `MODULES_DIR` to override.

**From a host without KVM (macOS), use the remote Linux box.** Use the `vmm-*` just recipes for remote operations, never SSH directly. The host is the `vmm_host` variable in the `justfile`.

```bash
just vmm-sync                     # rsync source to remote
just vmm-build                    # sync + build on remote
just vmm-build-release            # sync + release build
just vmm-test                     # sync + run all tests
just vmm-test-vmm                 # sync + run VMM tests only
just vmm-clippy                   # sync + clippy on remote
just vmm-run --kernel ...         # sync + build + run VMM
just vmm-demo                     # full demo: build + guest + run + query metrics
just vmm-demo-disk                # demo with a virtio-blk disk
just vmm-demo-query               # query metrics store from previous demo run
just vmm-demo-remote-write        # demo with Prometheus remote-write export (45s workload)
just vmm-guest                    # sync + build guest initramfs
just vmm-bench                    # sync + run write-path benchmarks
just vmm-bench-lifecycle 30       # VM lifecycle benchmark (15, 30 or 45 seconds)
just vmm-bench-capture            # run all lifecycle benchmarks (15/30/45s)
just vmm-bench-scale              # 10/50/100 concurrent VMMs
just vmm-shell                    # open SSH shell on remote
just vmm-ssh <command>            # run arbitrary command on remote
just vmm-check-kvm                # verify KVM availability
```

**Important**: `vmm-run` and `vmm-build` do `rsync --delete` which removes guest build artifacts (`out/`). Rebuild the guest after sync with `just vmm-guest`, or use `just vmm-ssh <command>` to avoid re-syncing.

**Remote environment**: The remote box pushes metrics to Prometheus via remote-write. Grafana dashboard is deployed via grafana-operator CRDs. See `deploy/README.md` for the full pipeline setup.

## Monitoring / Deploy

K8s manifests for the metrics pipeline live in `deploy/`:

- `deploy/k8s/` — GrafanaDashboard CR + ConfigMap (apply with `kubectl apply -f deploy/k8s/`)
- `deploy/grafana/` — Dashboard JSON source of truth
- `deploy/README.md` — Setup guide

## Key Design Documents

- `docs/VISION.md` — Project vision and non-goals
- `docs/MVP.md` — Detailed MVP plan with API surface, storage layout, and milestones
- `docs/MVP-ALT.md` — Alternative design exploration
- `docs/REPO_SETUP.md` — The original bootstrap plan (historical; see `CONTRIBUTING.md` for the current setup)
- `docs/IMPLEMENTATION.md` — Phase-by-phase implementation tracker
- `docs/BENCHMARK_PLAN.md` — Benchmark readiness plan (lifecycle benchmarks, scale investigation)
