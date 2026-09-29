#!/usr/bin/env bash
# Boot the test-mode image headless and check the serial boot banner.
#
# Usage: tools/test-serial.sh [--release]
#
# Fails if the build fails, QEMU runs past the timeout, QEMU exits with any
# status other than the isa-debug-exit success status (33), or the serial log
# does not contain exactly one "Axiom: booted" line.
#
# Environment:
#   AXIOM_TEST_TIMEOUT  seconds before QEMU is killed (default: 60)
#   QEMU, OVMF_CODE     see tools/qemu-env.sh
set -euo pipefail

repo_root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$repo_root"
# shellcheck source=tools/qemu-env.sh
source tools/qemu-env.sh

readonly banner="Axiom: booted"
# isa-debug-exit maps a guest write of v to host status (v << 1) | 1, so the
# kernel's ExitCode::Success (0x10) becomes 33.
readonly qemu_success_status=33

build_args=(--test)
case "${1:-}" in
    "") ;;
    --release) build_args+=(--release) ;;
    *)
        echo "usage: $0 [--release]" >&2
        exit 2
        ;;
esac

timeout_secs="${AXIOM_TEST_TIMEOUT:-60}"
if ! [[ "$timeout_secs" =~ ^[1-9][0-9]*$ ]]; then
    echo "error: AXIOM_TEST_TIMEOUT must be a positive integer" >&2
    exit 2
fi

resolve_qemu_env

image="$(tools/build-image.sh "${build_args[@]}" | tail -n 1)"
serial_log="target/test-serial.log"
timeout_marker="target/test-serial.timed-out"
rm -f "$serial_log" "$timeout_marker"

qemu_pid=""
watchdog_pid=""
cleanup() {
    if [[ -n "$watchdog_pid" ]]; then
        pkill -P "$watchdog_pid" 2>/dev/null || true
        kill "$watchdog_pid" 2>/dev/null || true
    fi
    if [[ -n "$qemu_pid" ]]; then
        kill "$qemu_pid" 2>/dev/null || true
    fi
    rm -f "$timeout_marker"
}
trap cleanup EXIT

echo "booting $image (timeout ${timeout_secs}s)" >&2
"$qemu" \
    "${qemu_machine_args[@]}" \
    -drive "format=raw,file=$image" \
    -display none \
    -monitor none \
    -serial "file:$serial_log" \
    -device isa-debug-exit,iobase=0xf4,iosize=0x04 \
    </dev/null &
qemu_pid=$!

(
    sleep "$timeout_secs"
    touch "$timeout_marker"
    kill "$qemu_pid" 2>/dev/null
) >/dev/null 2>&1 &
watchdog_pid=$!

status=0
wait "$qemu_pid" || status=$?
qemu_pid=""

fail() {
    echo "FAIL: $*" >&2
    echo "--- serial log ($serial_log) ---" >&2
    cat "$serial_log" >&2 2>/dev/null || echo "(no serial log)" >&2
    exit 1
}

if [[ -f "$timeout_marker" ]]; then
    fail "QEMU did not exit within ${timeout_secs}s"
fi
if ((status != qemu_success_status)); then
    fail "QEMU exit status $status (expected $qemu_success_status from isa-debug-exit)"
fi
banner_count="$(tr -d '\r' <"$serial_log" | grep -c -x -F "$banner" || true)"
if ((banner_count != 1)); then
    fail "expected exactly one '$banner' line on serial, found $banner_count"
fi

echo "PASS: '$banner' seen once on serial; QEMU exited with status $status"
