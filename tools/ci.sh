#!/usr/bin/env bash
# Run the checks that docs/DEVELOPMENT.md requires before declaring work
# complete. CI runs this script; it runs the same way locally.
#
# Usage: tools/ci.sh [checks|ext4|miri|linux-reference|qemu [N/M]|qemu-release [N/M]|kvm [REPEATS [CASE...]]|all]   (default: all)
#   checks  source layout, formatting, shell scripts (shellcheck), workspace
#           metadata, dependency policy (cargo-deny), clippy (normal image,
#           every kernel test feature, all of them at once, and the programs
#           for their own target), host unit tests, release image build, no
#           vector registers in the kernel, no crypto or AVX instructions and
#           no paths of this machine in the programs, third-party notices
#           (cargo-about)
#   ext4    compare generated ext4 images with e2fsprogs, and the committed
#           ext4 volumes with their hashes, and let e2fsck recover the disks of
#           the ext4 crash tests
#   miri    the host tests of the VirtIO drivers, the program heap and runtime locks
#   linux-reference  Ubuntu x86-64 fixture and owned probe chroots
#   qemu [N/M]          every QEMU test case, or shard N of M (tools/test-serial.sh)
#   qemu-release [N/M]  the same cases against release builds; not part of `all`
#   kvm [REPEATS [CASE...]]
#                       run the five SMP cases (or named x86-64 cases) under KVM
#                       with four CPUs, repeating REPEATS times (default: 100)
#                       and stopping at the first failure; not part of `all`
set -euo pipefail

repo_root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$repo_root"
# shellcheck source=tools/qemu-env.sh
source tools/qemu-env.sh

readonly KVM_CASES=(smp smp-ipc smp-unmap smp-files smp-lock)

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
    rustfmt --edition 2024 --check runtime/native/tests/sync.rs tests/compatibility/linux/probes/*.rs

    step "shellcheck tools/*.sh tools/mkext4/fixtures/*.sh tests/compatibility/linux/*.sh"
    require "brew install shellcheck, or apt-get install shellcheck" shellcheck
    shellcheck tools/*.sh tools/mkext4/fixtures/*.sh tests/compatibility/linux/*.sh

    step "Performance harness host tests"
    python3 -B -m unittest discover -s tests/integration/performance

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

    # The steps above see the programs as the kernel's target compiles them, and
    # this one as they ship.
    local package program_args=()
    for package in "${AXIOM_PROGRAMS[@]}" "${AXIOM_TEST_PACKAGES[@]}"; do
        program_args+=(-p "$package")
    done
    step "cargo clippy --all-targets of every program for $AXIOM_PROGRAM_TARGET"
    cargo clippy --all-targets "${AXIOM_PROGRAM_SETTINGS[@]}" "${program_args[@]}" -- -D warnings

    step "Clippy for the freestanding Linux probes"
    tests/compatibility/linux/build-probe.sh lint

    step "cargo clippy -p axiom-loader --target aarch64-unknown-uefi"
    cargo clippy -p axiom-loader --target aarch64-unknown-uefi -- -D warnings

    local arm_features arm_args
    for arm_features in "" qemu-test test-breakpoint test-panic; do
        arm_args=()
        if [[ -n "$arm_features" ]]; then
            arm_args=(--features "$arm_features")
        fi
        step "cargo clippy -p kernel --target aarch64-unknown-none-softfloat ${arm_args[*]+${arm_args[*]}}"
        cargo clippy -p kernel --target aarch64-unknown-none-softfloat ${arm_args[@]+"${arm_args[@]}"} -- -D warnings
    done

    step "cargo test --workspace --exclude kernel"
    cargo test --workspace --exclude kernel

    run_runtime_lock_checks

    step "UART transmit policy host tests"
    rustc --edition 2024 --test -D warnings kernel/src/arch/x86_64/serial/transmit.rs -o target/uart-transmit-tests
    target/uart-transmit-tests

    step "APIC timer calibration host tests"
    rustc --edition 2024 --test -D warnings kernel/src/arch/x86_64/calibration/measure.rs -o target/apic-calibration-tests
    target/apic-calibration-tests

    step "Local APIC configuration host tests"
    rustc --edition 2024 --test -D warnings kernel/src/arch/x86_64/local_apic/config.rs -o target/local-apic-tests
    target/local-apic-tests

    step "Vector state feature host tests"
    rustc --edition 2024 --test -D warnings kernel/src/arch/x86_64/vector/features.rs -o target/vector-feature-tests
    target/vector-feature-tests

    step "tools/build-image.sh --release"
    tools/build-image.sh --release

    # The same sources give the same archive on every machine, so this line can
    # be compared with a local build.
    step "digest of the boot archive"
    shasum -a 256 target/initramfs.img

    step "tools/check-vector-use.sh"
    tools/check-vector-use.sh target/x86_64-unknown-none/release/kernel

    step "tools/check-programs.sh"
    tools/check-programs.sh "${AXIOM_PROGRAMS[@]/#/$AXIOM_PROGRAM_DIR/}"

    step "tools/notices.sh"
    require "cargo install cargo-about --locked --version 0.9.3 --features cli" cargo-about
    tools/notices.sh
}

run_runtime_lock_checks() {
    step "runtime locks host tests"
    clippy-driver --edition 2024 --test -D warnings runtime/native/tests/sync.rs -o target/runtime-lock-tests
    target/runtime-lock-tests
}

run_runtime_lock_miri() {
    step "cargo miri test for the runtime locks"
    local fixture=target/runtime-lock-miri
    mkdir -p "$fixture"
    cat >"$fixture/Cargo.toml" <<'MANIFEST'
[package]
name = "runtime-lock-miri"
version = "0.0.0"
edition = "2024"

[lib]
path = "../../runtime/native/tests/sync.rs"

[workspace]
MANIFEST
    cargo miri test --manifest-path "$fixture/Cargo.toml" --lib
}

run_ext4() {
    step "tools/ext4-images.sh check"
    tools/ext4-images.sh check
}

# The VirtIO drivers share DMA memory with the device through raw pointers,
# so all their tests also run under Miri. Under `cfg(miri)` the ring-wrap
# tests make a few hundred requests instead of 65,835, and virtio-blk's
# simulated disk is smaller; `cargo test` runs the full sizes. The heap of the
# programs hands out raw memory and gives it back, so its tests run there too.
run_miri() {
    require "rustup component add miri" cargo miri

    step "cargo miri test -p virtio-core"
    cargo miri test -p virtio-core

    step "cargo miri test -p virtio-blk"
    cargo miri test -p virtio-blk

    step "cargo miri test -p virtio-net"
    cargo miri test -p virtio-net

    step "cargo miri test -p disk-protocol"
    cargo miri test -p disk-protocol

    step "cargo miri test -p program-heap"
    cargo miri test -p program-heap

    run_runtime_lock_miri
}

run_one_cpu() {
    step "AXIOM_CPUS=1 tools/test-serial.sh${*:+ $*} boot sched threads"
    AXIOM_CPUS=1 tools/test-serial.sh "$@" boot sched threads
}

run_qemu() {
    if (($# > 0)); then
        step "tools/test-serial.sh --shard $1"
        tools/test-serial.sh --shard "$1"

        step "tools/test-serial.sh --arch aarch64 --shard $1"
        tools/test-serial.sh --arch aarch64 --shard "$1"

        # The last shard also covers a machine with one CPU.
        if [[ "${1%/*}" == "${1#*/}" ]]; then
            run_one_cpu
        fi
    else
        step "tools/test-serial.sh"
        tools/test-serial.sh

        step "tools/test-serial.sh --arch aarch64 boot breakpoint panic"
        tools/test-serial.sh --arch aarch64 boot breakpoint panic

        run_one_cpu
    fi
}

run_qemu_release() {
    if (($# > 0)); then
        step "tools/test-serial.sh --release --shard $1"
        tools/test-serial.sh --release --shard "$1"

        step "tools/test-serial.sh --arch aarch64 --release --shard $1"
        tools/test-serial.sh --arch aarch64 --release --shard "$1"

        if [[ "${1%/*}" == "${1#*/}" ]]; then
            run_one_cpu --release
        fi
    else
        step "tools/test-serial.sh --release"
        tools/test-serial.sh --release

        step "tools/test-serial.sh --arch aarch64 --release boot breakpoint panic"
        tools/test-serial.sh --arch aarch64 --release boot breakpoint panic

        run_one_cpu --release
    fi
}

run_linux_case_suite() {
    local pid code=0
    "$@" &
    pid=$!
    trap 'trap "" INT TERM; kill -TERM "$pid" 2>/dev/null || :; wait "$pid" || :; exit 130' INT
    trap 'trap "" INT TERM; kill -TERM "$pid" 2>/dev/null || :; wait "$pid" || :; exit 143' TERM
    wait "$pid" || code=$?
    trap - INT TERM
    return "$code"
}

run_linux_reference() {
    local suite=tests/compatibility/linux
    local runner="$suite/reference.py"
    local binary
    local linux=(python3 -B "$runner")
    if [[ "$(uname -s)" == Linux && "$(id -u)" != 0 ]]; then
        if ! sudo -n true; then
            echo "Linux leg absent. Chroot requires root or passwordless sudo. Comparison incomplete." >&2
            return 5
        fi
        if [[ -n "${RUNNER_TEMP:-}" ]]; then
            linux=(sudo -n env "RUNNER_TEMP=$RUNNER_TEMP" "${linux[@]}")
        else
            linux=(sudo -n "${linux[@]}")
        fi
    fi

    require "install Python 3.10 or newer" python3
    step "Linux reference harness tests"
    python3 -B -m unittest discover -s "$suite" -p 'test_*.py'

    step "Build the owned Linux probes"
    "$suite/build-probe.sh"
    (umask 077; mkdir -p target/tmp)

    local output=target/linux-probes
    step "Run and compare the Linux probe"
    run_linux_case_suite "${linux[@]}" run probe \
        "$output/write-exit-build" >"$output/probe.frames"
    python3 -B "$runner" compare probe "$suite/probe.expected.frames" "$output/probe.frames"

    step "Run and compare the Linux startup probe"
    run_linux_case_suite "${linux[@]}" run startup \
        "$output/startup-build" >"$output/startup.frames"
    python3 -B "$runner" compare startup "$suite/startup.expected.frames" "$output/startup.frames"

    step "Run and compare the Linux I/O and memory probes"
    run_linux_case_suite "${linux[@]}" run io \
        "$output/io-probe-build" >"$output/io.frames"
    python3 -B "$runner" compare io "$suite/io.expected.frames" "$output/io.frames"

    step "Fetch, run and compare the Linux applets"
    binary="$(python3 -B "$runner" fetch)"
    run_linux_case_suite "${linux[@]}" run applets \
        "$binary" >"$output/applets.frames"
    python3 -B "$runner" compare applets "$suite/applets.expected.frames" "$output/applets.frames"
}

print_kvm_host_info() {
    local cpu_model="" kernel_info qemu_version
    if [[ -r /proc/cpuinfo ]]; then
        cpu_model="$(awk -F': ' '/^model name[[:space:]]*:/ { print $2; exit }' /proc/cpuinfo)"
    fi
    if [[ -z "$cpu_model" ]]; then
        cpu_model="$(uname -m)"
    fi
    kernel_info="$(uname -srm)"
    qemu_version="$("$qemu" --version | sed -n '1p')"

    echo "host cpu: $cpu_model"
    echo "host kernel: $kernel_info"
    echo "qemu: $qemu_version"
}

run_kvm() {
    local repeats="${1:-100}"
    if ! [[ "$repeats" =~ ^[1-9][0-9]*$ ]]; then
        echo "error: repeats must be a positive integer (got '$repeats')" >&2
        exit 2
    fi

    local kvm_cases=()
    if (($# >= 2)); then
        shift
        kvm_cases=("$@")
    else
        kvm_cases=("${KVM_CASES[@]}")
    fi

    AXIOM_ACCEL=kvm AXIOM_CPUS=4 resolve_qemu_env x86_64
    print_kvm_host_info
    echo "kvm run: repeats=$repeats cpus=4 cases=${kvm_cases[*]}"

    step "AXIOM_ACCEL=kvm AXIOM_CPUS=4 tools/test-serial.sh --repeat $repeats ${kvm_cases[*]}"
    AXIOM_ACCEL=kvm AXIOM_CPUS=4 tools/test-serial.sh --repeat "$repeats" "${kvm_cases[@]}"
}

usage() {
    echo "usage: $0 [checks|ext4|miri|linux-reference|qemu [N/M]|qemu-release [N/M]|kvm [REPEATS [CASE...]]|all]" >&2
    exit 2
}

target="${1:-all}"
case "$target" in
    checks)
        (($# <= 1)) || usage
        run_checks
        ;;
    ext4)
        (($# <= 1)) || usage
        run_ext4
        ;;
    miri)
        (($# <= 1)) || usage
        run_miri
        ;;
    linux-reference)
        (($# <= 1)) || usage
        run_linux_reference
        ;;
    qemu)
        (($# <= 2)) || usage
        if (($# == 2)); then
            run_qemu "$2"
        else
            run_qemu
        fi
        ;;
    qemu-release)
        (($# <= 2)) || usage
        if (($# == 2)); then
            run_qemu_release "$2"
        else
            run_qemu_release
        fi
        ;;
    kvm)
        shift
        run_kvm "$@"
        ;;
    all)
        (($# <= 1)) || usage
        run_checks
        run_ext4
        run_miri
        run_qemu
        ;;
    *) usage ;;
esac
