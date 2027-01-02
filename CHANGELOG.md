# Changelog

All notable changes to this project are documented here. The format is
based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/) and
this project adheres to [Semantic Versioning](https://semver.org/).

## [unreleased]

### Features

- *(schema)* Define core types — SchemaConfig, TierConfig, ConsolidationFn, LabelMatcher
- *(slab)* Implement memory-mapped slab file format
- *(ring)* Implement ring buffer with wraparound and lazy iterators
- *(series)* Implement series registration with label routing and persistence
- *(store)* Implement top-level Store API with create/open/register/record
- *(query)* Implement tier-aware query with auto-selection and metadata
- *(consolidate)* Implement tiered consolidation engine (Phase 2)
- *(export,cli)* Add drain/export API and CLI commands (Phase 3)
- *(export)* Add Prometheus remote-write client behind feature flag
- *(demo-vmm)* Scaffold rondo-demo-vmm crate with metrics integration (Phase 4)
- *(demo-vmm)* Implement VMM boot, vCPU loop, metrics, and HTTP API
- *(demo-vmm)* Add guest kernel and initramfs build scripts (task 4.11)
- *(demo-vmm)* Make guest workload duration tunable via kernel cmdline
- Add VMM lifecycle benchmark targets and fix vmm-demo query
- *(cli)* Add label-filtered series queries
- *(vmm)* Add Prometheus remote-write export thread
- *(vmm)* Add virtio-blk device over virtio-mmio transport
- *(bench)* Add scale benchmark B — 10/50/100 concurrent VMMs
- *(remote-write)* Add --external-labels and scale benchmark remote-write
- *(vmm)* Redesign scale dashboard for fleet-level storytelling
- *(vmm)* Run the demo guest locally, on NixOS as well as Debian
- *(slab)* [**breaking**] Let a second process read a store safely

### Bug Fixes

- *(test)* Make tier cascade test more robust
- *(vmm)* Boot Linux guest to completion with halt detection
- *(cli)* Fix metadata parsing and add --range all query support
- Use vmm_uptime_seconds for benchmark data point counts
- *(bench)* Harden scale benchmark for real remote execution
- *(bench)* Fix scale benchmark based on real 10-VM test run
- *(test)* Widen tier cascade test data range and fix TOML formatting
- *(vmm)* Fix clippy lints for Rust 1.93 (manual_range_contains, collapsible_if)
- *(vmm)* Fix clippy lints in block device (cast_possible_truncation, collapsible_if)
- Avoid a pipefail race in labels.sh that newer shellcheck flags
- *(slab)* Load from a read-only mapping without atomics (12A)
- *(slab)* [**breaking**] One writer per store, and undo an interrupted write (12B)
- *(series)* [**breaking**] Give each schema's tiers that schema's series (12C)
- *(store)* [**breaking**] Refuse what is out of range before it is used (12D)
- *(slab)* Make every shared access atomic, on both sides (12H)
- *(slab)* Give each slab file one writable owner (12I)
- *(slab)* Refuse a write while another is open, in every build (12J)
- *(store)* Do not open a store without its series index (12K)
- *(ring)* Read a sparse ring the same before and after a reopen (12L)
- *(store)* Check a batch's retention for every schema first (12M)
- *(slab)* Keep expired rows expired across a recovery (12N)

### Refactor

- *(demo-vmm)* Use host kernel instead of building from source

### Documentation

- Add MVP implementation guide with phased plan and quality gates
- Add crate-level Quick Start example and re-export primary API types
- *(benchmarks)* Add comparison benchmarks and documentation (Phase 5)
- Update Phase 4 acceptance criteria
- Update Phase 4 implementation status after VMM boot success
- Add benchmark plan and update project docs
- Update benchmark plan with verified results
- Add Grafana dashboard CRD and remote-write pipeline docs
- Add remote-write troubleshooting to deploy README
- Check off tasks 4.4, 4.7 and Phase 4 acceptance in IMPLEMENTATION.md
- Add Benchmark B results from 10/50/100 VM scale test
- Describe the just and mise setup, add CONTRIBUTING and SECURITY
- Add investigations into cross-process readers and slab access

### Performance

- Add criterion benchmark for record() hot path — ~4ns per write

### Styling

- Apply shellcheck and shfmt fixes to benchmark_scale.sh
- Apply cargo fmt to workspace

### Testing

- *(store)* Add end-to-end integration tests for store lifecycle
- *(slab)* Prove the reader and writer contract with processes and Miri (12E)
- *(store)* Do not take a reused inode number for the same file
- *(slab)* Run the multi-process tests one at a time in a process

### Miscellaneous Tasks

- Add CI workflows, CLAUDE.md, dual license files, and fix clippy config
- Add Makefile for local and remote VMM development workflow
- Gitignore consolidation_demo_store example output
- Update deny.toml for cargo-deny 0.19 and pin path dep versions
- Bump MSRV to 1.93
- Bump MSRV check to 1.93
- Move to Rust 1.101 and declare a 1.88 minimum in every crate
- Replace the Makefile with a justfile and run CI through it
- Set the minimum Rust version to 1.100, the same as naos

