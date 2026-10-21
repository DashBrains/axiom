#!/usr/bin/env bash
# Run the checks that docs/BUILD_SPEC.md requires before declaring work
# complete. CI runs this script; it runs the same way locally.
#
# Usage: tools/ci.sh [checks|miri|qemu|all]   (default: all)
#   checks  source layout, formatting, shell scripts (shellcheck), workspace
#           metadata, dependency policy (cargo-deny), clippy (normal image,
#           every kernel test feature, and all of them at once), host unit
#           tests, release image build
#   miri    the VirtIO drivers' host tests under Miri
#   qemu    every QEMU test case (tools/test-serial.sh)
set -euo pipefail

repo_root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$repo_root"

step() {
    echo "==> $*" >&2
}

# Fails with a clear message when a tool the checks need is missing.
# Usage: require INSTALL-HINT COMMAND...
require() {
    local install="$1"
    shift
    if ! "$@" --version >/dev/null 2>&1; then
        echo "ci.sh: $* is not installed ($install)" >&2
        exit 1
    fi
}

# Kernel test features, read from the manifest so new cases are covered.
kernel_test_features() {
    grep -E '^(qemu-test|test-[a-z0-9-]+) = ' kernel/Cargo.toml | cut -d' ' -f1
}

run_checks() {
    step "tools/check-layout.sh"
    tools/check-layout.sh

    step "cargo fmt --all --check"
    cargo fmt --all --check

    step "shellcheck tools/*.sh"
    require "brew install shellcheck, or apt-get install shellcheck" shellcheck
    shellcheck tools/*.sh

    step "cargo metadata"
    cargo metadata --format-version 1 --no-deps >/dev/null

    step "cargo deny check"
    require "cargo install cargo-deny --locked --version 0.20.2" cargo-deny
    cargo deny check

    step "cargo clippy --workspace --all-targets"
    cargo clippy --workspace --all-targets -- -D warnings

    local feature
    for feature in $(kernel_test_features); do
        step "cargo clippy --workspace --all-targets --features kernel/$feature"
        cargo clippy --workspace --all-targets --features "kernel/$feature" -- -D warnings
    done

    # One test image leaves most code unused, so dead code in the test code
    # is checked with every case at once.
    local all_cases
    all_cases="kernel/lint-all-cases$(kernel_test_features | sed 's|^|,kernel/|' | tr -d '\n')"
    step "cargo clippy --workspace --all-targets --features kernel/lint-all-cases,<every test feature>"
    cargo clippy --workspace --all-targets --features "$all_cases" -- -D warnings

    step "cargo test --workspace --exclude kernel"
    cargo test --workspace --exclude kernel

    step "tools/build-image.sh --release"
    tools/build-image.sh --release
}

# The VirtIO drivers share DMA memory with the device through raw pointers,
# so their tests also run under Miri. The skipped tests drive tens of
# thousands of requests through the same ring accesses the others make; Miri
# would take hours on them, and they still run under `cargo test`.
run_miri() {
    require "rustup component add miri" cargo miri

    step "cargo miri test -p virtio-core"
    cargo miri test -p virtio-core -- \
        --skip indices_wrap_and_descriptors_recycle

    step "cargo miri test -p virtio-blk"
    cargo miri test -p virtio-blk -- \
        --skip initialization_negotiates_and_sizes_the_queue \
        --skip malformed_completions_reset_the_device \
        --skip ranges_and_lengths_are_checked \
        --skip reads_writes_and_flushes_round_trip \
        --skip ring_indices_wrap_around

    step "cargo miri test -p virtio-net"
    cargo miri test -p virtio-net
}

run_qemu() {
    step "tools/test-serial.sh"
    tools/test-serial.sh
}

case "${1:-all}" in
    checks) run_checks ;;
    miri) run_miri ;;
    qemu) run_qemu ;;
    all)
        run_checks
        run_miri
        run_qemu
        ;;
    *)
        echo "usage: $0 [checks|miri|qemu|all]" >&2
        exit 2
        ;;
esac
