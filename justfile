# justfile — task runner for rondo.
#
# just is the only task runner in this repo; there is no Makefile. Run `just`
# with no arguments to list recipes, and `just ci` before opening a PR. Tools
# are pinned in mise.toml (`mise install`).

set shell := ["bash", "-eu", "-o", "pipefail", "-c"]

# Recipes act on the whole workspace. Name a crate to narrow one, e.g.
# `just crate=rondo test`. rondo-demo-vmm needs Linux/KVM to do anything, but
# it builds (to a stub) everywhere, so `--workspace` is safe on macOS too.

crate := ""
packages := if crate == "" { "--workspace" } else { "-p " + crate }

# Remote Linux box for VMM work from a host without KVM. Override per run:
# `just vmm_host=me@box vmm-build`.

vmm_host := "donald@10.10.11.33"
vmm_dir := "~/rondo"
vmm_cargo := ". ~/.cargo/env && cd " + vmm_dir
vmm_kernel := "rondo-demo-vmm/guest/out/bzImage"
vmm_initramfs := "rondo-demo-vmm/guest/out/initramfs.cpio"
vmm_cmdline := "console=ttyS0 earlyprintk=ttyS0 reboot=k panic=1 noapic notsc clocksource=jiffies lpj=1000000 rdinit=/init"
vmm_remote_write := "https://prometheus.fartlab.dev/api/v1/write"
vmm_guest_build := "cd rondo-demo-vmm/guest && ./build.sh && cd " + vmm_dir

# The nightly that `just miri` runs. Miri ships only with nightly, so this is
# a third toolchain next to the development one (mise.toml) and the minimum
# supported one (Cargo.toml). Nothing is built or released with it. CI reads
# both values from here.

miri_toolchain := "nightly-2026-12-20"
miri_flags := "-Zmiri-strict-provenance -Zmiri-symbolic-alignment-check"

_default:
    @just --list --unsorted

# Build the workspace; extra args (e.g. --release) are passed through
[group('build')]
build *args:
    cargo build {{ packages }} {{ args }}

# Build the docs, treating rustdoc warnings as errors
[group('build')]
doc:
    RUSTDOCFLAGS="-D warnings" cargo doc {{ packages }} --all-features --no-deps

# Remove build artifacts
[group('build')]
clean:
    cargo clean

# Format all Rust and TOML
[group('format')]
fmt:
    cargo fmt --all
    RUST_LOG=warn taplo fmt

# Verify Rust and TOML formatting without modifying anything
[group('format')]
fmt-check:
    cargo fmt --all -- --check
    RUST_LOG=warn taplo fmt --check

# The second line is rondo with no feature on, which is how most consumers
# build it; the first turns on prometheus-remote-write.

# Lint with clippy, warnings as errors
[group('lint')]
clippy:
    cargo clippy {{ packages }} --all-features --all-targets -- -D warnings
    cargo clippy -p rondo --all-targets -- -D warnings

# Check dependencies for advisories, licences, and sources
[group('lint')]
deny:
    cargo deny check

# Lint YAML files
[group('lint')]
lint-yaml:
    yamllint .

# Lint GitHub Actions workflows
[group('lint')]
lint-actions:
    actionlint

# Lint Markdown files
[group('lint')]
lint-md:
    markdownlint-cli2 "*.md" "docs/**/*.md" "deploy/**/*.md"

# Lint shell scripts
[group('lint')]
lint-shell:
    shellcheck scripts/*.sh rondo-demo-vmm/guest/*.sh

# Run every linter
[group('lint')]
lint: clippy deny lint-yaml lint-actions lint-md lint-shell

# Run the test suite with nextest; extra args are passed through
[group('test')]
test *args:
    cargo nextest run {{ packages }} --all-features {{ args }}

# Run the test suite in a release build, where debug assertions are off
[group('test')]
test-release *args:
    cargo nextest run {{ packages }} --all-features --release {{ args }}

# Run the slab code over plain memory under Miri (installs the pinned nightly)
[group('test')]
miri *args:
    #!/usr/bin/env bash
    set -euo pipefail
    rustup toolchain install "{{ miri_toolchain }}" --profile minimal \
        --component miri --component rust-src --no-self-update
    # `rustup run`, because under mise `cargo` is not rustup's proxy and does
    # not understand `+toolchain`. Its own target directory, so that it does
    # not evict the ordinary build.
    MIRIFLAGS="{{ miri_flags }}" CARGO_TARGET_DIR=target/miri \
        rustup run "{{ miri_toolchain }}" cargo miri test -p rondo --lib pure_buffer {{ args }}

# Run the doctests, which nextest does not
[group('test')]
test-doc:
    cargo test {{ packages }} --all-features --doc

# Generate an lcov coverage report at lcov.info
[group('test')]
coverage:
    cargo llvm-cov nextest {{ packages }} --all-features --lcov --output-path lcov.info

# Build an HTML coverage report and open it in a browser
[group('test')]
coverage-html:
    cargo llvm-cov nextest {{ packages }} --all-features --html --open

# Run the criterion benchmarks; extra args go to criterion (e.g. record)
[group('bench')]
bench *args:
    cargo bench -p rondo -- {{ args }}

# Run the write-path comparison benchmark
[group('bench')]
bench-compare:
    cargo run -p rondo --release --example benchmark_comparison

# Build the guest for this host: a link to its kernel, and a busybox initramfs
[group('demo')]
guest:
    ./rondo-demo-vmm/guest/build.sh

# Boot the demo guest under KVM on this host; extra args go to the VMM (e.g. --disk vmm_disk.img)
[group('demo')]
demo *args: guest
    rm -rf vmm_metrics
    cargo run -p rondo-demo-vmm -- --kernel {{ vmm_kernel }} --initramfs {{ vmm_initramfs }} {{ args }}
    @echo '=== Post-run metrics store ==='
    cargo run -q -p rondo-cli -- info vmm_metrics

# Check that the workspace builds on the minimum supported Rust version
[group('gate')]
msrv:
    #!/usr/bin/env bash
    set -euo pipefail
    version="$(sed -n 's/^rust-version = "\(.*\)"$/\1/p' Cargo.toml)"
    test -n "$version"
    rustup toolchain install "$version" --profile minimal --no-self-update
    # By path: under mise `cargo` is not rustup's proxy, so `+version` is not understood.
    "$(rustup which --toolchain "$version" cargo)" check --workspace --all-features --all-targets --locked

# Print the changelog for unreleased commits
[group('release')]
changelog:
    git-cliff --unreleased

# Write CHANGELOG.md again from the commit history
[group('release')]
changelog-write:
    git-cliff -o CHANGELOG.md

# Pre-commit gate: formatting, clippy, and tests
[group('gate')]
check: fmt-check clippy test
    @echo "✓ Pre-commit checks passed"

# Everything CI runs, plus the repo linters
[group('gate')]
ci: fmt-check lint test test-release test-doc doc
    @echo "✓ CI checks passed"

# ─── Remote VMM (Linux/KVM box) ──────────────────────────────────────────
#
# These sync the source to `vmm_host` and build, test or run there. On a
# Linux host with /dev/kvm the plain recipes above, `just guest` and
# `just demo` do the same locally.
# vmm-sync is `rsync --delete`, which removes the guest artifacts on the
# remote (guest/out); `just vmm-guest` builds them again.

# Sync source to the remote box
[group('vmm')]
vmm-sync:
    rsync -az --delete --exclude target/ --exclude .git/ --exclude .claude/ \
        --exclude consolidation_demo_store/ ./ {{ vmm_host }}:{{ vmm_dir }}/

# Run a command in the project directory on the remote box
[group('vmm')]
vmm-ssh +cmd:
    ssh {{ vmm_host }} {{ quote(vmm_cargo + " && " + cmd) }}

# Open a shell on the remote box in the project directory
[group('vmm')]
vmm-shell:
    ssh -t {{ vmm_host }} 'cd {{ vmm_dir }} && exec $SHELL -l'

# Verify KVM is available on the remote box
[group('vmm')]
vmm-check-kvm:
    ssh {{ vmm_host }} "ls -l /dev/kvm && lscpu | grep -i virtual"

# Build rondo-demo-vmm on the remote box
[group('vmm')]
vmm-build: vmm-sync
    ssh {{ vmm_host }} "{{ vmm_cargo }} && cargo build -p rondo-demo-vmm"

# Build rondo-demo-vmm (release) on the remote box
[group('vmm')]
vmm-build-release: vmm-sync
    ssh {{ vmm_host }} "{{ vmm_cargo }} && cargo build -p rondo-demo-vmm --release"

# Run all tests on the remote box
[group('vmm')]
vmm-test: vmm-sync
    ssh {{ vmm_host }} "{{ vmm_cargo }} && cargo nextest run --workspace"

# Run only the demo VMM's tests on the remote box
[group('vmm')]
vmm-test-vmm: vmm-sync
    ssh {{ vmm_host }} "{{ vmm_cargo }} && cargo nextest run -p rondo-demo-vmm"

# Run clippy on the remote box
[group('vmm')]
vmm-clippy: vmm-sync
    ssh {{ vmm_host }} "{{ vmm_cargo }} && cargo clippy --workspace --all-targets -- -D warnings"

# Run the demo VMM on the remote box, e.g. just vmm-run --kernel ...
[group('vmm')]
vmm-run *args: vmm-build
    ssh {{ vmm_host }} "{{ vmm_cargo }} && cargo run -p rondo-demo-vmm -- {{ args }}"

# Run the write-path benchmarks on the remote box
[group('vmm')]
vmm-bench: vmm-sync
    ssh {{ vmm_host }} "{{ vmm_cargo }} && cargo run -p rondo --release --example benchmark_comparison"

# Build the guest kernel and initramfs on the remote box
[group('vmm')]
vmm-guest: vmm-sync
    ssh {{ vmm_host }} "cd {{ vmm_dir }}/rondo-demo-vmm/guest && ./build.sh"

# Remove build artifacts on the remote box
[group('vmm')]
vmm-clean:
    ssh {{ vmm_host }} "{{ vmm_cargo }} && cargo clean"

# Build the guest, run the demo end to end, and query the metrics afterwards
[group('vmm-demo')]
vmm-demo: vmm-build
    ssh {{ vmm_host }} "{{ vmm_cargo }} && {{ vmm_guest_build }} && \
        rm -rf vmm_metrics && \
        cargo run -p rondo-demo-vmm -- \
            --kernel {{ vmm_kernel }} \
            --initramfs {{ vmm_initramfs }} && \
        echo '' && echo '=== Post-run metrics store ===' && \
        cargo run -p rondo-cli -- info vmm_metrics && \
        echo '' && echo '=== vCPU IO exits (tier 0) ===' && \
        cargo run -p rondo-cli -- query vmm_metrics 'vcpu_exits_total{reason=io}' --range all --tier 0 --format csv | tail -20"

# Run the demo with a virtio-blk disk
[group('vmm-demo')]
vmm-demo-disk: vmm-build
    ssh {{ vmm_host }} "{{ vmm_cargo }} && {{ vmm_guest_build }} && \
        rm -rf vmm_metrics && \
        cargo run -p rondo-demo-vmm -- \
            --kernel {{ vmm_kernel }} \
            --initramfs {{ vmm_initramfs }} \
            --disk vmm_disk.img && \
        echo '' && echo '=== Post-run metrics store ===' && \
        cargo run -p rondo-cli -- info vmm_metrics && \
        echo '' && echo '=== Block I/O reads (tier 0) ===' && \
        cargo run -q -p rondo-cli -- query vmm_metrics 'blk_requests_total{op=read}' --range all --tier 0 --format csv 2>/dev/null | tail -20"

# Query the metrics store left by a previous vmm-demo
[group('vmm-demo')]
vmm-demo-query:
    ssh {{ vmm_host }} "{{ vmm_cargo }} && \
        cargo run -p rondo-cli -- info vmm_metrics && \
        echo '' && echo '=== Series list ===' && \
        cargo run -p rondo-cli -- info vmm_metrics 2>&1 | grep -E '^\s+-' || true"

# Run the demo with Prometheus remote-write export (45s workload)
[group('vmm-demo')]
vmm-demo-remote-write: vmm-build
    ssh {{ vmm_host }} "{{ vmm_cargo }} && {{ vmm_guest_build }} && \
        rm -rf vmm_metrics && \
        cargo run -p rondo-demo-vmm -- \
            --kernel {{ vmm_kernel }} \
            --initramfs {{ vmm_initramfs }} \
            --cmdline '{{ vmm_cmdline }} workload_duration=45' \
            --disk vmm_disk.img \
            --remote-write {{ vmm_remote_write }} && \
        echo '' && echo '=== Post-run metrics store ===' && \
        cargo run -p rondo-cli -- info vmm_metrics && \
        echo '' && echo '=== Export cursor ===' && \
        cat vmm_metrics/cursor_prometheus.json 2>/dev/null || echo '(no cursor: remote-write may not have pushed yet)'"

# One VM lifecycle of `seconds`, then count the captured data points.
_vmm-lifecycle seconds:
    ssh {{ vmm_host }} "{{ vmm_cargo }} && {{ vmm_guest_build }} && \
        rm -rf vmm_metrics && \
        cargo run -p rondo-demo-vmm -- \
            --kernel {{ vmm_kernel }} \
            --initramfs {{ vmm_initramfs }} \
            --cmdline '{{ vmm_cmdline }} workload_duration={{ seconds }}' && \
        echo '' && echo '=== {{ seconds }}s VM lifecycle: metrics store ===' && \
        cargo run -p rondo-cli -- info vmm_metrics && \
        echo '' && echo '=== Data point counts ===' && \
        cargo run -q -p rondo-cli -- query vmm_metrics vmm_uptime_seconds --range all --tier 0 --format csv 2>/dev/null | grep -c '^[0-9]' | xargs -I{} echo 'vmm_uptime_seconds: {} data points (expected ~{{ seconds }})'"

# Run a VM lifecycle benchmark of 15, 30 or 45 seconds
[group('vmm-bench')]
vmm-bench-lifecycle seconds="15": vmm-build (_vmm-lifecycle seconds)

# Run the 15/30/45s lifecycle benchmarks and compare capture rates
[group('vmm-bench')]
vmm-bench-capture: vmm-build (_vmm-lifecycle "15") (_vmm-lifecycle "30") (_vmm-lifecycle "45")
    @echo "=== Benchmark C (ephemeral VM data capture) complete ==="

# Run the scale benchmark (10/50/100 VMMs); pass --remote-write URL to export
[group('vmm-bench')]
vmm-bench-scale *args: vmm-build-release
    ssh {{ vmm_host }} "{{ vmm_cargo }} && {{ vmm_guest_build }} && \
        ./scripts/benchmark_scale.sh \
            --counts '10 50 100' \
            --duration 15 \
            --kernel {{ vmm_dir }}/{{ vmm_kernel }} \
            --initramfs {{ vmm_dir }}/{{ vmm_initramfs }} {{ args }}"

# Run the scale benchmark with Prometheus remote-write
[group('vmm-bench')]
vmm-bench-scale-remote-write: (vmm-bench-scale "--remote-write" vmm_remote_write)
