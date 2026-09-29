#!/usr/bin/env bash
# Boot test-mode images headless and check their serial output.
#
# Usage: tools/test-serial.sh [--release] [CASE...]
#
# Cases (default: all, in this order):
#   boot          exactly one "Axiom: booted"; QEMU exits with success (33)
#   breakpoint    int3 is reported and returns; QEMU exits with success (33)
#   panic         intentional panic is reported; QEMU exits with failure (35)
#   page-fault    unmapped read is reported; QEMU exits with failure (35)
#   double-fault  stack overflow is reported via the IST; failure (35)
#   memory        heap and frame-allocator checks pass; success (33)
#   heap-oom      oversized allocation takes the fatal path; failure (35)
#   timer         ticks advance and two tasks share the executor; success (33)
#
# Every case also fails if the build fails, QEMU runs past the timeout, or
# the boot banner does not appear exactly once. Serial logs are kept at
# target/test-serial-CASE.log.
#
# Environment:
#   AXIOM_TEST_TIMEOUT  seconds before QEMU is killed, per case (default: 60)
#   QEMU, OVMF_CODE     see tools/qemu-env.sh
set -euo pipefail

repo_root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$repo_root"
# shellcheck source=tools/qemu-env.sh
source tools/qemu-env.sh

# isa-debug-exit maps a guest write of v to host status (v << 1) | 1, so the
# kernel's ExitCode::Success (0x10) becomes 33 and ExitCode::Failure (0x11) 35.
readonly status_success=33
readonly status_failure=35
readonly all_cases=(boot breakpoint panic page-fault double-fault memory heap-oom timer)

build_args=()
cases=()
for arg in "$@"; do
    case "$arg" in
        --release) build_args+=(--release) ;;
        boot | breakpoint | panic | page-fault | double-fault | memory | heap-oom | timer) cases+=("$arg") ;;
        *)
            echo "usage: $0 [--release] [${all_cases[*]}]..." >&2
            exit 2
            ;;
    esac
done
if ((${#cases[@]} == 0)); then
    cases=("${all_cases[@]}")
fi

timeout_secs="${AXIOM_TEST_TIMEOUT:-60}"
if ! [[ "$timeout_secs" =~ ^[1-9][0-9]*$ ]]; then
    echo "error: AXIOM_TEST_TIMEOUT must be a positive integer" >&2
    exit 2
fi

resolve_qemu_env

qemu_pid=""
watchdog_pid=""
stop_background() {
    if [[ -n "$watchdog_pid" ]]; then
        pkill -P "$watchdog_pid" 2>/dev/null || true
        kill "$watchdog_pid" 2>/dev/null || true
        wait "$watchdog_pid" 2>/dev/null || true
        watchdog_pid=""
    fi
    if [[ -n "$qemu_pid" ]]; then
        kill "$qemu_pid" 2>/dev/null || true
        qemu_pid=""
    fi
}
trap stop_background EXIT

# Boots $image with serial captured to $log. Sets `status` and `timed_out`.
run_qemu() {
    local image=$1 marker="$log.timed-out"
    rm -f "$log" "$marker"
    "$qemu" \
        "${qemu_machine_args[@]}" \
        -drive "format=raw,file=$image" \
        -display none \
        -monitor none \
        -serial "file:$log" \
        -device isa-debug-exit,iobase=0xf4,iosize=0x04 \
        </dev/null &
    qemu_pid=$!
    (
        sleep "$timeout_secs"
        touch "$marker"
        kill "$qemu_pid" 2>/dev/null
    ) >/dev/null 2>&1 &
    watchdog_pid=$!

    status=0
    wait "$qemu_pid" || status=$?
    qemu_pid=""
    stop_background
    timed_out=0
    if [[ -f "$marker" ]]; then
        timed_out=1
        rm -f "$marker"
    fi
}

case_failed=0
fail_case() {
    echo "FAIL [$case]: $*" >&2
    case_failed=1
}

clean_log() {
    tr -d '\r' <"$log" 2>/dev/null || true
}

expect_status() {
    if ((status != $1)); then
        fail_case "QEMU exit status $status (expected $1)"
    fi
}

# expect_lines ERE COUNT: exactly COUNT serial lines match the ERE.
expect_lines() {
    local count
    count="$(clean_log | grep -c -E -- "$1" || true)"
    if ((count != $2)); then
        fail_case "expected $2 line(s) matching '$1', found $count"
    fi
}

# first_line ERE: prints the line number of the first match, or 0.
first_line() {
    local line
    line="$(clean_log | grep -n -E -- "$1" | head -n 1 | cut -d: -f1)"
    echo "${line:-0}"
}

check_case() {
    expect_lines '^Axiom: booted$' 1
    case "$case" in
        boot)
            expect_status "$status_success"
            ;;
        breakpoint)
            expect_status "$status_success"
            expect_lines '^EXCEPTION: BREAKPOINT at 0x[0-9a-f]+$' 1
            expect_lines '^test breakpoint: returned$' 1
            if (($(first_line '^EXCEPTION: BREAKPOINT') > $(first_line '^test breakpoint: returned$'))); then
                fail_case "breakpoint report came after the return message"
            fi
            ;;
        panic)
            expect_status "$status_failure"
            expect_lines '^KERNEL PANIC at .+: intentional test panic$' 1
            ;;
        page-fault)
            expect_status "$status_failure"
            expect_lines '^KERNEL PANIC at .+: EXCEPTION: PAGE FAULT accessing 0xdeadbeef000, ' 1
            ;;
        double-fault)
            expect_status "$status_failure"
            expect_lines '^KERNEL PANIC at .+: EXCEPTION: DOUBLE FAULT, ' 1
            ;;
        memory)
            expect_status "$status_success"
            expect_lines '^Axiom: memory [0-9]+ KiB usable in [0-9]+ regions, ' 1
            expect_lines '^test memory: heap ok, ' 1
            expect_lines '^test memory: frames ok, [1-9][0-9]* handed out ' 1
            ;;
        heap-oom)
            expect_status "$status_failure"
            expect_lines '^KERNEL PANIC( at .+)?: memory allocation of [0-9]+ bytes failed$' 1
            ;;
        timer)
            expect_status "$status_success"
            expect_lines '^test timer: [0-9]+ ticks \([0-9]+ ms at 100 Hz\), tasks polled [1-9][0-9]* and [1-9][0-9]* times in [0-9]+ rounds, ' 1
            ;;
    esac
}

failed_cases=()
for case in "${cases[@]}"; do
    case_failed=0
    log="target/test-serial-$case.log"
    if [[ "$case" == boot ]]; then
        image_args=(--test)
    else
        image_args=(--test-case "$case")
    fi

    if ! image="$(tools/build-image.sh ${build_args[@]+"${build_args[@]}"} "${image_args[@]}" | tail -n 1)"; then
        fail_case "image build failed"
    else
        echo "[$case] booting $image (timeout ${timeout_secs}s)" >&2
        run_qemu "$image"
        if ((timed_out)); then
            fail_case "QEMU did not exit within ${timeout_secs}s"
        else
            check_case
        fi
    fi

    if ((case_failed)); then
        echo "--- serial log ($log) ---" >&2
        cat "$log" >&2 2>/dev/null || echo "(no serial log)" >&2
        failed_cases+=("$case")
    else
        echo "PASS [$case]: QEMU exited with status $status"
    fi
done

if ((${#failed_cases[@]})); then
    echo "FAILED: ${failed_cases[*]}" >&2
    exit 1
fi
echo "PASS: all ${#cases[@]} case(s)"
