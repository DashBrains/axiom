#!/usr/bin/env bash
# Run the checks that docs/BUILD_SPEC.md requires before declaring work
# complete. CI runs this script; it runs the same way locally.
#
# Usage: tools/ci.sh [checks|qemu|all]   (default: all)
#   checks  source layout, formatting, clippy (normal image and every kernel test feature),
#           host unit tests, workspace metadata, release image build
#   qemu    every QEMU test case (tools/test-serial.sh)
set -euo pipefail

repo_root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$repo_root"

step() {
    echo "==> $*" >&2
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

    step "cargo metadata"
    cargo metadata --format-version 1 --no-deps >/dev/null

    step "cargo clippy --workspace --all-targets"
    cargo clippy --workspace --all-targets -- -D warnings

    local feature
    for feature in $(kernel_test_features); do
        step "cargo clippy --workspace --all-targets --features kernel/$feature"
        cargo clippy --workspace --all-targets --features "kernel/$feature" -- -D warnings
    done

    step "cargo test --workspace --exclude kernel"
    cargo test --workspace --exclude kernel

    step "tools/build-image.sh --release"
    tools/build-image.sh --release
}

run_qemu() {
    step "tools/test-serial.sh"
    tools/test-serial.sh
}

case "${1:-all}" in
    checks) run_checks ;;
    qemu) run_qemu ;;
    all)
        run_checks
        run_qemu
        ;;
    *)
        echo "usage: $0 [checks|qemu|all]" >&2
        exit 2
        ;;
esac
