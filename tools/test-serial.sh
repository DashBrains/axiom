#!/usr/bin/env bash
# Boot test-mode images headless and check their serial output.
#
# Usage: tools/test-serial.sh [--arch ARCH] [--release] [--shard N/M] [--repeat N] [CASE...]
#        tools/test-serial.sh [--arch ARCH] --list-cases
#
# The cases (default: all, in table order) and the sessions that make each
# one up are defined once, in `session_table` below: how a session is
# driven, its network, data disk, and CPU, and a one-line description. The
# usage message, the case list, and the argument checks derive from it; the
# per-case expectations are in `check_case`.
#
# Every case also fails if the build fails, QEMU runs past the timeout, or
# the boot banner does not appear exactly once on its checked output. Serial
# logs (the full transcript for interactive sessions) are kept at
# target/test-serial-SESSION.log, with aarch64- before ARM64 session names.
#
# Interactive sessions talk to the guest through QEMU's `pipe` chardev:
# input goes through a FIFO (target/test-serial-SESSION.in) and output is
# written to a regular file that the script polls. Each shell line is sent
# only after the previous prompt appears (or, for `@text` steps, the script
# waits for the text and the prompt printed after it), and every step has
# its own timeout.
#
# Output: per case, `PASS [CASE]: ...` on stdout, or `FAIL [CASE]: ...`
# lines and the serial log on stderr; at the end `PASS: all N case(s)`
# (or `PASS: shard N/M (K of T case(s))` with `--shard`) or `FAILED: ...`.
# Each case also prints one machine-readable line on stdout when it finishes:
#
#   RESULT case=NAME result=pass|fail boots=N status=S seconds=T accel=A [cpus=C [cpu_thread=multi]] [reason=TEXT]
#
# `boots` is the number of boots that ran; `status` is QEMU's exit status
# for the last of them (`none` if QEMU did not run, as when the build
# fails); `seconds` is the case's wall time; `accel` is the QEMU accelerator
# (`tcg` or `kvm`). `reason`, only on failure and always last, is the first
# failure message, newlines replaced by spaces.
#
# Environment:
#   AXIOM_TEST_TIMEOUT  seconds before QEMU is killed, per case (default: 60)
#   AXIOM_STEP_TIMEOUT  seconds to wait for each shell prompt or expected text
#                       (default: 30)
#   AXIOM_CPUS          x86-64 CPUs for cases without a fixed topology (default: 4)
#   AXIOM_ACCEL         x86-64 accelerator: tcg (default) or kvm (x86-64 Linux)
#   AXIOM_NET_PORT      UDP port of QEMU's end of the test network; netpeer
#                       uses the next one (default: 47201). Use a different
#                       value for each of several runs at once.
#   QEMU, OVMF_CODE, OVMF_VARS (x86-64)
#   QEMU_AARCH64, AAVMF_CODE, AAVMF_VARS (ARM64)
#                       see tools/qemu-env.sh
set -euo pipefail

repo_root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$repo_root"
# shellcheck source=tools/qemu-env.sh
source tools/qemu-env.sh

# x86-64's isa-debug-exit maps 0x10 and 0x11 to 33 and 35.
# ARM64 semihosting supplies those two host statuses directly.
readonly status_success=33
readonly status_failure=35

# The kernel shell's banner names the workspace version, as a pattern.
workspace_version="$(sed -n 's/^version = "\(.*\)"$/\1/p' Cargo.toml)"
readonly banner_pattern="^Axiom ${workspace_version//./\\.}\$"

# One row per session, in run order, as fields separated by `|`:
#
#   session      A case's name, or `CASE-N` for its Nth boot after the first.
#                A case is a row without the `-N` suffix; its boots are that
#                row and the `CASE-N` rows after it.
#   image        The kernel test case that is built and booted: `self` is
#                the session's own case, `plain` the generic test image, and
#                `normal` the production image.
#   drive        `batch` for a session that runs to QEMU's exit by itself,
#                `screen` for QEMU monitor capture and exit, or a name
#                from `drive_guest`. The `shell` and `input` drivers handle
#                their own steps. The others use `drive_session`.
#   network      `-`, or `peer [lease=SECONDS] [dns=ADDRESS]`: a NIC whose
#                only neighbor is netpeer, with the DHCP lease and DNS server
#                it hands out (defaults: 3600 s, 10.0.2.2).
#   disk         The `prepare_data_disk` kind. `fat` is the read-only volume
#                shared by the whole run; every other kind is the case's own
#                disk, which later boots reopen with `keep`.
#   cpu          `-` for the default model (with RDRAND), or a `-cpu` model.
#   description  One line, last, and without `|`.
readonly x86_session_table=(
    'boot|plain|batch|-|fat|-|exactly one boot banner; QEMU exits with success'
    'breakpoint|self|batch|-|fat|-|int3 is reported and returns'
    'panic|self|batch|-|fat|-|an intentional panic is reported; QEMU exits with failure'
    'page-fault|self|batch|-|fat|-|an unmapped read is reported; QEMU exits with failure'
    'double-fault|self|batch|-|fat|-|a stack overflow is reported through the IST; failure'
    'bad-root|self|batch|-|fat|-|activating a root that is not a page-table frame panics (P7); failure'
    'memory|self|batch|-|fat|-|heap, refused mappings, device memory, and frame allocator'
    'heap-oom|self|batch|-|fat|-|an oversized allocation takes the fatal path; failure'
    'timer|self|batch|-|fat|-|ticks advance and two tasks share the executor'
    'apic|self|apic|-|fat|-|interrupt takeover, calibrated ticks, spurious interrupt, COM1, and MSI/MSI-X'
    'apic-pit|self|batch|-|fat|-|the local timer falls back to the PIT channel 2 reference'
    'apic-no-reference|self|batch|-|fat|-|boot stops when neither reference clock is usable'
    'apic-no-acpi|self|batch|-|fat|-|boot stops without an ACPI root'
    'shell|self|shell|-|fixture|-|a scripted session of the kernel shell, ending with reboot'
    'user|self|batch|-|fat|-|a ring-3 program writes via int 0x80 and exits; the kernel stays responsive'
    'user-negative|self|batch|-|fat|-|bad syscall arguments and handles are rejected, ring-3 faults contained'
    'user-copy|self|batch|peer|fat|-|calls whose pages are absent, leave, or change wait, retry, or fail without effect'
    'mem-objects|self|batch|-|fat|-|ring-3 programs create, map, share, split, and unmap memory objects, and leave none behind'
    'mem-negative|self|batch|-|fat|-|the memory calls refuse bad arguments, overlaps, and exhausted limits in order and without effect'
    'mem-program|self|batch|-|fat|-|an ordinary program maps, protects, runs its own code, and grows, empties, and exhausts its heap'
    'shm|self|batch|-|fat|-|a 1 MiB shared count request, object lifetimes, and channel readiness'
    'shm-negative|self|batch|-|fat|-|refused authority, permissions, waits, and capacity limits on shared memory'
    'msg|self|batch|-|fat|-|message transfers, sender labels, and endpoint closure'
    'msg-call|self|batch|-|fat|-|channel calls, reply matching, deadlines and teardown'
    'msg-negative|self|batch|-|fat|-|message validation, resource limits, and cycle rules'
    'stop|self|batch|peer|fat|-|a thread stops from every wait and from the middle of a change, and leaves nothing'
    'last-close|self|batch|-|fat|-|the close of the last handle returns when the process and all that went with it are gone'
    'delegate-end|self|batch|-|fat|-|process teardown, ended address spaces, and changes and waits in another process'
    'delegate-spawn|self|batch|-|fat|-|a ring-3 loader, start records, and cleanup after interrupted creation'
    'delegate-negative|self|batch|-|fat|-|delegated process refusals, resource limits, and creation through the runtime'
    'jobs-root|self|batch|-|fat|-|root job charges, reservation and backing release'
    'delegate-smp|self|batch|-|-|-|four-CPU delegated teardown and remote unmap/protect confirmation'
    'limits|self|batch|-|fat|-|programs grow past 1,000 handles and use all 2,048 objects, and the heap has no room for a process'
    'fault-wait|self|batch|-|fat|-|a program that touches an unfinished change waits, or faults at once'
    'threads|self|batch|-|fat|-|several threads in one program start, end, wait, and work beside each other'
    'threads-negative|self|batch|-|fat|-|the thread calls refuse bad arguments, wrong states, and exhausted limits in order'
    'thread-program|self|batch|-|fat|-|an ordinary program runs closures as threads, joins them, and fails to start them'
    'tls|self|batch|-|fat|-|programs have thread-local variables in each thread, with alignments up to a page'
    'futex|self|batch|-|fat|-|threads wait for a word in memory, alone and through a shared object, and no wake is lost'
    'futex-2|self|batch|-|fat|-|four CPUs run the programs that use word waits and locks'
    'waitset|self|batch|peer|fat|-|one wait for many channels, processes, threads, and the network device, and their entries go with their handles'
    'timers|self|batch|-|fat|-|timers in wait sets are due on their grid, in turn with channels, and change while threads wait'
    'timers-2|self|batch|-|fat|-|four CPUs run the wait-set timer program with a running clock'
    'elf|self|batch|-|fat|-|a ramdisk ELF is validated, mapped W^X, prints, and exits 42'
    'elf-malformed|self|batch|-|fat|-|corrupted ELF images are rejected before mapping'
    'abi-version|self|batch|-|fat|-|spawn accepts and refuses programs by their ABI version note'
    'process|self|batch|-|fat|-|50 spawn/wait/destroy cycles leak nothing; address-space and handle checks'
    'handles|self|batch|-|fat|-|duplicate, close, and yield syscalls from ring 3'
    'sched|self|batch|-|fat|-|spinners never freeze the kernel, sleepers are not polled, kills leak nothing'
    'fpu-preempt|self|batch|-|fat|-|boot 1: programs keep their x87 and SSE registers across switches'
    'fpu-preempt-2|self|batch|-|fat|max|boot 2: the same on a CPU with AVX and more'
    'input|self|input|-|fat|-|a thread blocked in read stays off the CPU until a line arrives'
    'serial-input|self|batch|-|fat|-|COM1 handoff, output status, receive pulse and a blocked reader on several CPUs'
    'serial-input-2|serial-input|batch|-|fat|-|panic while a secondary holds the COM1 receiver'
    'fs|self|batch|-|fat|-|the RAM file system from ring 3, with counts back at baseline'
    'fs-negative|self|batch|-|fat|-|file rights, kind misuse, bad paths, and capacity exhaustion fail cleanly'
    'spawn|self|batch|-|fat|-|user-space spawn/wait from ring 3: grants, refusals, crashes, and kills leak nothing'
    'userland|self|userland|-|fat|-|usermode sh and its utilities, exit back to the kernel shell, a second session'
    'block|self|batch|-|fixture|-|the VirtIO block device: reads, write/flush/reread, refusals, errors, recovery'
    'device-reset|self|batch|-|fat|-|two disks behind root ports that no driver owns: owners, checks, resets, and a failed one'
    'udev-reset|self|batch|-|fat|-|a program gets a device: its first reset, a stuck one that keeps its memory, last handles, and waits'
    'udev-stop|self|batch|-|fat|-|one process drives a device, which ends with a stop, its last handle, or its driver'
    'udev-blk|self|batch|-|fat|-|the driver of a disk takes its interrupts and pins its memory, also if it is killed in a read'
    'udev-driver|self|batch|-|fat-rw|-|a program drives a disk for its client, through bad requests, kills, bad answers, and 50 rounds'
    'udev-set|self|batch|-|fat|-|one wait set for a device, its interrupts, a channel, and a timer, also across the end of a use'
    'udev-set-2|self|batch|-|fat|-|four CPUs run the driver that waits for its device and interrupt'
    'udev-restart|self|restart|-|fat|-|a restart turns bus mastering off in every device that a program had'
    'udev-negative|self|serial_burst|-|fat|-|device refusals, direct port access and revocation, and serial input ownership'
    'udev-negative-2|self|batch|-|fat|-|a running sibling sees grants and withdrawal on another CPU'
    'fat|self|batch|-|fat|-|the read-only FAT32 volume at /disk from ring 3, with counts at baseline'
    'disk|self|disk|-|fat|-|ls, cat, and stat on the FAT32 volume through sh, and the host listing it'
    'fat-write|self|batch|-|fat-full|-|boot 1: a nearly-full writable FAT32 volume from ring 3, left unsynced'
    'fat-write-2|disk|unclean|-|keep|-|boot 2: the unclean volume mounts read-only; reads work, writes are refused'
    'persist|disk|persist|-|fat-rw|-|boot 1: sh creates, removes, and syncs files on a writable volume'
    'persist-2|disk|persist_reboot|-|keep|-|boot 2: the same content reads back after the reboot'
    'edit|self|batch|-|fat-full|-|the editor from injected keys, including saves that fail on a full or failing disk'
    'editor|disk|editor|-|fat-rw|-|boot 1: edit through sh with raw keys: edit, save, discard a change'
    'editor-2|disk|editor_reboot|-|keep|-|boot 2: the saved text is still there'
    'ipc|self|batch|-|fat|-|channels from ring 3: messages, limits, handle transfers, wakeups, the wcd service'
    'service|disk|service|-|fat|-|wc through sh reaches the running boot service'
    'services|self|batch|-|fat|-|wait_any, endpoint cycles, and the boot service under concurrent clients'
    'net|self|batch|peer|fat|-|the VirtIO network device from ring 3 against netpeer'
    'netd|self|batch|peer|fat|-|the network service: ARP, ICMP, malformed frames, timeouts, concurrent clients'
    'dns|self|batch|peer lease=20|fat|-|DHCP (a 20 s lease, renewed) and DNS in the network service'
    "tcp|self|batch|peer|fat|-|the network service's TCP client against netpeer's scripted ports"
    'http|self|batch|peer|fat-rw|-|fetch over HTTP against netpeer, saving files to a writable volume'
    'clock|self|batch|peer|fat|-|boot 1, with RDRAND: wall-clock time and entropy on the pinned clock'
    'clock-2|self|batch|peer|fat|qemu64|boot 2, without RDRAND: random is Unavailable'
    'https|self|batch|peer|fat-tls|-|boot 1, with RDRAND: HTTPS in fetch, every bad server refused by reason'
    'https-2|self|batch|peer|keep|qemu64|boot 2, without RDRAND: HTTPS refused, HTTP works'
    'route|self|batch|peer dns=192.0.2.80|fat|-|routing: netpeer is the router, with a host behind it'
    'ping|disk|ping|peer|fat-tls|-|ping, net, host, nc, and fetch through sh and the network service'
    'smp-lock|self|step|-|-|-|boot 1: locks in their order, what the CPU holds, and which code is a handler'
    'smp-lock-2|self|step|-|-|-|boot 2: a lock out of order panics with both names'
    'smp-lock-3|self|step|-|-|-|boot 3: so do two locks of one rank'
    'smp-lock-4|self|step|-|-|-|boot 4: a park with a lock panics'
    'smp-lock-5|self|step|-|-|-|boot 5: so does a switch'
    'smp-lock-6|self|step|-|-|-|boot 6: so does the return to a program'
    'smp-lock-7|self|step|-|-|-|boot 7: a lock in an interrupt handler panics'
    'smp-lock-8|self|step|-|-|-|boot 8: the same while the console is locked, with a whole report'
    'smp-lock-9|self|step|-|-|-|boot 9: a CPU that asks again for its own lock panics and does not wait'
    'smp-lock-10|self|step|-|-|-|boot 10: the lock of an interrupt source with interrupts on panics'
    'smp-lock-11|self|step|-|-|-|boot 11: so do interrupts that are on when it is released'
    'smp-lock-12|self|step|-|-|-|boot 12: a message on a vector that no device has had stops every kernel'
    'smp-lock-13|self|step|-|-|-|boot 13: confirmation with a lock panics'
    'smp-lock-14|self|step|-|-|-|boot 14: confirmation with interrupts off panics'
    'smp-lock-15|self|step|-|-|-|boot 15: two queued CPUs take the lock before its old owner'
    'smp-lock-16|self|step|-|-|-|boot 16: two pair locks without OBJECTS panic'
    'smp-lock-17|self|step|-|-|-|boot 17: a pair instance cannot be acquired again under OBJECTS'
    'smp-lock-18|self|step|-|-|-|boot 18: a set cannot precede a pair under OBJECTS'
    'smp-lock-19|self|step|-|-|-|boot 19: OBJECTS cannot leave two pair locks held'
    'smp-lock-20|self|step|-|-|-|boot 20: a space cannot precede a process under OBJECTS'
    'smp-lock-21|self|step|-|-|-|boot 21: a pair cannot precede a space under OBJECTS'
    'smp-lock-22|self|step|-|-|-|boot 22: two locks of another class panic under OBJECTS too'
    'cpu-data|self|step|-|-|-|boot 1: the kernel sets the registers of a CPU itself, and each CPU has its own stacks'
    'cpu-data-2|self|step|-|-|-|boot 2: the kernel cannot write to a read-only page'
    'cpu-data-3|self|step|-|-|-|boot 3: an NMI has a stack of its own'
    'cpu-data-4|self|step|-|-|-|boot 4: also during a double fault, which it leaves alone'
    'exceptions|self|step|-|-|-|boot 1: every entry from ring 3 and every return to it, with faults, marks, and refused frames'
    'exceptions-2|self|step|-|-|-|boot 2: a return to the kernel with a bad frame panics'
    'exceptions-3|self|step|-|-|-|boot 3: a debug trap in the kernel has a stack of its own and panics'
    'exceptions-4|self|step|-|-|-|boot 4: so does a machine check'
    'exceptions-5|self|step|-|-|-|boot 5: an NMI while a program runs panics by name'
    'exceptions-6|self|step|-|-|-|boot 6: so does a machine check'
    'exceptions-7|self|step|-|-|-|boot 7: so does a double fault'
    'exceptions-8|self|step|-|-|-|boot 8: the handler of an NMI cannot go back to a program'
    'exceptions-9|self|step|-|-|-|boot 9: a debug trap at the return to a program panics'
    'exceptions-10|self|step|-|-|-|boot 10: fault-port authority, report ordering, retries, and teardown'
    'tickets|self|batch|-|-|-|foreign processes: start reports, 100 int 0x80 and 100 syscall calls, alternating threads, page faults, separate launcher, server teardown, and legacy wait'
    'linux-probe|self|batch|-|linux-probe|-|a ring-3 Linux launcher, service and owned guest'
    'linux-applets|self|batch|-|linux-applets|-|four pinned BusyBox applet cases'
    'linux-startup|self|batch|-|linux-startup|-|owned Linux entry, auxiliary vector, TLS and raw exit probe'
    'linux-io|self|batch|-|linux-io|-|owned Linux file, partial I/O, memory and terminal fault probes'
    'linux-stop|self|batch|-|linux-stop|-|Linux service stops and empty getuid counts'
    'linux-batch|self|step|-|linux-stop|-|timing and counting runs with one and four simultaneous Linux guests'
    'linux-batch-2|self|step|-|linux-stop|-|time four guests'
    'linux-batch-3|self|step|-|linux-stop|-|count one guest'
    'linux-batch-4|self|step|-|linux-stop|-|count four guests'
    'tickets-negative|self|batch|-|-|-|foreign process permissions, no-handle refusals, space limits, register bounds, and trap matrix'
    'tickets-stop|self|batch|-|-|-|foreign stop requests, report ordering, and CPU confirmation'
    'tickets-stop-smp|tickets-stop|batch|-|-|-|the foreign stop race cases on four CPUs'
    'cpu-start|self|step|-|-|-|one CPU and return of unused startup frames'
    'cpu-start-2|self|step|-|-|-|two CPUs and a nudge with the secondary timer masked'
    'cpu-start-3|self|step|-|-|-|eight CPUs and return of all startup frames'
    'cpu-start-4|self|step|-|-|-|ignore a ninth CPU'
    'cpu-start-5|self|step|-|-|-|the boot CPU stops its peer and reports a panic'
    'cpu-start-6|self|step|-|-|-|a panic halts the boot CPU holding the console and a secondary waiting to print'
    'cpu-start-7|self|step|-|fat-rw|-|reboot halts the secondary CPU holding PCI and leaves a clean disk'
    'cpu-start-8|self|step|-|-|-|two CPUs panic together and only one reports'
    'cpu-start-9|self|step|-|-|-|reboot retries a failed send and waits for a slow halt'
    'cpu-start-10|self|step|-|-|-|reboot waits one shot after the final accepted send'
    'cpu-start-11|self|step|-|-|-|a panic on the reboot owner reports once'
    'cpu-start-12|self|step|-|-|-|reboot halts if the last ICR write stays pending'
    'cpu-start-13|self|step|-|-|-|a panic observes a halt after its last timer shot'
    'cpu-start-late|self|batch|-|-|-|refuse a late CPU and a CPU with a different setting without losing a later CPU'
    'cpu-start-late-2|self|batch|-|-|-|a running CPU panics while another is still starting'
    'cpu-start-late-3|self|batch|-|-|-|mismatching CPUs that answered leave no startup frames reserved'
    'cpu-start-no-frame|self|batch|-|-|-|one CPU boots when there is no free startup frame below 1 MiB'
    'smp|self|batch|-|fat|-|four CPUs run user threads, preserve registers across migration, and stop a remote thread'
    'smp-files|self|batch|-|fat-rw|-|ordered file and disk turns, marks, reserved open slots, and reboot'
    'smp-files-2|self|batch|-|fat-rw|-|writers on separate CPUs share one file position and a disk turn at reboot'
    'smp-holds|self|batch|-|fat-rw|-|marks and ends directly before a hold, endpoints in a queue that is released, and the bytes of the console'
    'smp-ipc|self|batch|-|-|-|wakes, marks, and ends at each point of a switch and of the idle steps'
    'smp-ipc-2|self|batch|-|-|-|messages and calls wake peers with their timers masked'
    'smp-stress|self|batch|-|fat|max|four processes meet at a barrier, share memory, and append to a file'
    'smp-unmap|self|step|-|-|-|boot 1: faults on old translations, entries and memory that change meanwhile, and the roots of a CPU'
    'smp-unmap-2|self|step|-|-|-|boot 2: an entry with more access than its record panics'
    'smp-unmap-3|self|step|-|-|-|boot 3: so does a page without a record'
    'smp-unmap-4|self|step|-|-|-|boot 4: and a record without its page'
    'smp-unmap-5|self|step|-|-|-|boot 5: page tables that a CPU uses are not freed'
    'smp-unmap-6|self|step|-|-|-|boot 6: nor are those that it is about to use'
    'smp-unmap-7|self|step|-|-|-|boot 7: an entry that is executable over a read-only record panics'
    'smp-unmap-8|self|step|-|-|-|boot 8: eight CPUs confirm changes to access'
    'smp-unmap-9|self|step|-|-|-|boot 9: a migrating unmap confirms the CPU still running its sibling'
    'framebuffer-panic|self|screen|-|-|-|a panic interrupts a framebuffer write and appears below the boot log'
    'framebuffer-boot|normal|screen|-|-|-|the production image shows its boot log through shell startup without a serial port'
)

arch=x86_64
build_args=()
cases=()
shard=""
shard_set=0
repeats=1
repeats_set=0
list_cases=0
while (($#)); do
    case "$1" in
        --arch)
            if (($# < 2)); then
                echo "error: --arch needs an architecture" >&2
                exit 2
            fi
            arch="$2"
            shift
            ;;
        --release) build_args+=(--release) ;;
        --shard)
            if (($# < 2)); then
                echo "error: --shard needs N/M" >&2
                exit 2
            fi
            if ((shard_set)); then
                echo "error: --shard may be given only once" >&2
                exit 2
            fi
            shard="$2"
            shard_set=1
            shift
            ;;
        --repeat)
            if (($# < 2)); then
                echo "error: --repeat needs a positive integer" >&2
                exit 2
            fi
            if ((repeats_set)); then
                echo "error: --repeat may be given only once" >&2
                exit 2
            fi
            repeats="$2"
            repeats_set=1
            shift
            ;;
        --list-cases) list_cases=1 ;;
        *) cases+=("$1") ;;
    esac
    shift
done
image_target_for_arch "$arch" >/dev/null

log_arch=""
exit_args=(-device "isa-debug-exit,iobase=0xf4,iosize=0x04")
if [[ "$arch" == aarch64 ]]; then
    build_args+=(--arch "$arch")
    log_arch="aarch64-"
    exit_args=(-semihosting-config "enable=on,target=native")
    session_table=(
        'boot|plain|batch|-|-|-|exactly one boot banner; QEMU exits with success'
        'breakpoint|self|batch|-|-|-|BRK is reported and returns'
        'panic|self|batch|-|-|-|an intentional panic is reported; QEMU exits with failure'
    )
else
    session_table=("${x86_session_table[@]}")
fi
readonly session_table

# Whether the table has a session named $1.
has_session() {
    local row
    for row in "${session_table[@]}"; do
        if [[ "${row%%|*}" == "$1" ]]; then
            return 0
        fi
    done
    return 1
}

# Sets the session_* variables from the row of the session named $1.
load_session() {
    local row name
    for row in "${session_table[@]}"; do
        IFS='|' read -r name session_image session_drive session_net session_disk \
            session_cpu _ <<<"$row"
        if [[ "$name" == "$1" ]]; then
            return 0
        fi
    done
    echo "error: no session named $1 in session_table" >&2
    exit 1
}

# Whether $1 names a case, as opposed to a later boot (`CASE-N`) or nothing.
is_case() {
    has_session "$1" && [[ "$1" != *-[2-9] && "$1" != *-[12][0-9] ]]
}

# How many boots case $1 takes.
case_boots() {
    local boots=1
    while has_session "$1-$((boots + 1))"; do
        boots=$((boots + 1))
    done
    echo "$boots"
}

all_cases=()
for session_row in "${session_table[@]}"; do
    if is_case "${session_row%%|*}"; then
        all_cases+=("${session_row%%|*}")
    fi
done
readonly all_cases

if ((list_cases)); then
    if ((shard_set || repeats_set || ${#cases[@]} > 0)); then
        echo "error: --list-cases cannot be combined with --shard, --repeat, or named cases" >&2
        exit 2
    fi
    printf '%s\n' "${all_cases[@]}"
    exit 0
fi

if ((repeats_set)) && ! [[ "$repeats" =~ ^[1-9][0-9]*$ ]]; then
    echo "error: --repeat must be a positive integer (got '$repeats')" >&2
    exit 2
fi

if ((shard_set)); then
    if ! [[ "$shard" =~ ^[1-9][0-9]*/[1-9][0-9]*$ ]]; then
        echo "error: --shard must be N/M with positive integers (got '$shard')" >&2
        exit 2
    fi
    shard_index="${shard%%/*}"
    shard_total="${shard#*/}"
    if ((${#shard_index} > 9 || ${#shard_total} > 9 || shard_index > shard_total)); then
        echo "error: --shard requires 1 <= N <= M (got '$shard')" >&2
        exit 2
    fi
    if ((${#cases[@]} > 0)); then
        echo "error: --shard cannot be combined with named cases" >&2
        exit 2
    fi
fi

for arg in ${cases[@]+"${cases[@]}"}; do
    if ! is_case "$arg"; then
        echo "usage: $0 [--arch ARCH] [--release] [--shard N/M] [${all_cases[*]}]..." >&2
        exit 2
    fi
done

# One boot and image build usually takes about 12 seconds in CI, with
# 6 seconds for each additional boot. These cases need different estimates.
case_seconds() {
    local name="$1"
    local boots="$2"
    case "$name" in
        cpu-start) echo 96 ;;
        smp-lock) echo 90 ;;
        exceptions | linux-batch) echo 60 ;;
        smp-unmap) echo 51 ;;
        fat-write) echo 45 ;;
        limits) echo 39 ;;
        udev-negative) echo 35 ;;
        udev-driver) echo 31 ;;
        udev-stop) echo 30 ;;
        clock | fpu-preempt | waitset) echo 26 ;;
        dns | netd) echo 24 ;;
        tcp) echo 23 ;;
        udev-blk) echo 22 ;;
        futex) echo 27 ;;
        fs-negative) echo 21 ;;
        linux-probe) echo 18 ;;
        threads) echo 17 ;;
        *) echo "$((12 + 6 * (boots - 1)))" ;;
    esac
}

# Assign the longest cases first to the part with the lowest total, then
# run each part in table order. Every boot of a case stays in the same part.
select_shard() {
    local part index name weight sorted lightest
    local -a weights totals assignment
    for index in "${!all_cases[@]}"; do
        name="${all_cases[index]}"
        weights[index]="$(case_seconds "$name" "$(case_boots "$name")")"
    done
    sorted="$(
        for index in "${!weights[@]}"; do
            printf '%s %s\n' "${weights[index]}" "$index"
        done | LC_ALL=C sort -k1,1nr -k2,2n
    )"

    for ((part = 0; part < shard_total; part++)); do
        totals[part]=0
    done
    while read -r weight index; do
        lightest=0
        for ((part = 1; part < shard_total; part++)); do
            if ((totals[part] < totals[lightest])); then
                lightest="$part"
            fi
        done
        totals[lightest]=$((totals[lightest] + weight))
        assignment[index]="$lightest"
    done <<<"$sorted"

    for index in "${!all_cases[@]}"; do
        if ((assignment[index] == shard_index - 1)); then
            cases+=("${all_cases[index]}")
        fi
    done
}

if ((shard_set)); then
    select_shard
    if ((${#cases[@]} == 0)); then
        echo "PASS: shard $shard (0 of ${#all_cases[@]} case(s))"
        exit 0
    fi
elif ((${#cases[@]} == 0)); then
    cases=("${all_cases[@]}")
fi

timeout_secs="${AXIOM_TEST_TIMEOUT:-60}"
if ! [[ "$timeout_secs" =~ ^[1-9][0-9]*$ ]]; then
    echo "error: AXIOM_TEST_TIMEOUT must be a positive integer" >&2
    exit 2
fi
step_timeout_secs="${AXIOM_STEP_TIMEOUT:-30}"
if ! [[ "$step_timeout_secs" =~ ^[1-9][0-9]*$ ]]; then
    echo "error: AXIOM_STEP_TIMEOUT must be a positive integer" >&2
    exit 2
fi
readonly shell_prompt="axiom> "

if ((${#cases[@]} > 0)); then
    resolve_qemu_env "$arch"
    if [[ "$arch" == x86_64 ]]; then
        # The shared FAT32 volume is rebuilt once per run (attach_data_disk).
        rm -f target/test-fat-disk.img
    fi
fi

qemu_pid=""
watchdog_pid=""
peer_pid=""
private_fixture_dir=""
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
    if [[ -n "$private_fixture_dir" ]]; then
        rm -f "$private_fixture_dir/fixture.img"
        rmdir "$private_fixture_dir"
        private_fixture_dir=""
    fi
}
trap stop_background EXIT

# Whether the loaded session is driven over serial.
is_interactive() {
    [[ "$session_drive" != batch && "$session_drive" != screen ]]
}

# Whether the loaded session gets the NIC and netpeer.
has_network() {
    [[ "$session_net" != - ]]
}

# Attaches the loaded session's data disk: sets `data_disk_args`.
attach_data_disk() {
    local image=$1 disk="target/test-disk-$case.img"
    case "$session_disk" in
        fat) disk=target/test-fat-disk.img ;;
        linux-*)
            local scratch="${RUNNER_TEMP:-target/tmp}"
            mkdir -p "$scratch" || return
            private_fixture_dir="$(mktemp -d "$scratch/axiom-linux.XXXXXXXX")" || return
            disk="$private_fixture_dir/fixture.img"
            ;;
    esac

    prepare_data_disk "$session_disk" "$disk" "$image"
}

# Starts netpeer for the loaded session and sets `net_args` to the NIC that
# reaches it. The `dns` session sees a lease renewed (a 20 s lease renews at
# 10 s); the `route` session's DNS server is the host behind the router.
start_netpeer() {
    local lease=3600 dns=10.0.2.2 option
    for option in ${session_net#peer}; do
        case "$option" in
            lease=*) lease="${option#lease=}" ;;
            dns=*) dns="${option#dns=}" ;;
        esac
    done

    cargo build -q -p netpeer
    target/debug/netpeer --listen "127.0.0.1:$net_peer_port" --guest "127.0.0.1:$net_guest_port" \
        --log "target/test-netpeer-$session.log" --seconds "$timeout_secs" --lease "$lease" \
        --dns "$dns" &
    peer_pid=$!

    prepare_network_args
    net_args=("${network_args[@]}")
}

# Ends netpeer after the session. Frames QEMU sent just before exiting may
# still be queued: a quit frame behind them lets the peer handle them and
# log its totals. A peer that already quit on the guest's own frame ignores
# this one.
stop_netpeer() {
    if ! target/debug/netpeer --quit "127.0.0.1:$net_peer_port"; then
        kill "$peer_pid" 2>/dev/null || true
    fi
    wait "$peer_pid" 2>/dev/null || true
    peer_pid=""
}

# Plays the loaded session's script over serial.
drive_guest() {
    case "$session_drive" in
        shell) drive_shell ;;
        input) drive_input ;;
        apic) drive_apic ;;
        serial_burst) drive_serial_burst ;;
        step) drive_step ;;
        userland) drive_session "${userland_steps[@]}" ;;
        disk) drive_session "${disk_steps[@]}" ;;
        persist) drive_session "${persist_steps[@]}" ;;
        persist_reboot) drive_session "${persist_reboot_steps[@]}" ;;
        unclean) drive_session "${unclean_steps[@]}" ;;
        editor) drive_session "${editor_steps[@]}" ;;
        editor_reboot) drive_session "${editor_reboot_steps[@]}" ;;
        service) drive_session "${service_steps[@]}" ;;
        ping) drive_session "${ping_steps[@]}" ;;
        restart) drive_session ;;
        *)
            echo "error: session $session has no driver named $session_drive" >&2
            exit 1
            ;;
    esac
}

drive_serial_burst() {
    local step_timeout_secs=$timeout_secs
    wait_for_text 'udev-negative: send serial burst' || return 0
    local i burst=''
    for ((i = 0; i < 30; i++)); do
        burst+="0123456789"
    done
    printf '%s' "$burst" >&4
}

# Puts the test disks behind root ports, where QEMU gives them a
# function-level reset. The second one also has an I/O BAR. Sets
# `device_args`.
attach_port_disks() {
    local number legacy vectors disk limit
    local disks=(1 2)
    if [[ "$session" == udev-negative || "$session" == udev-negative-2 ]]; then
        disks+=(4)
    fi
    for number in "${disks[@]}"; do
        disk="target/test-port-disk-$number.img"
        rm -f "$disk"
        dd if=/dev/zero of="$disk" bs=1024 count=1024 2>/dev/null
        # The first one has more entries in its MSI-X table than a driver can have
        # interrupts.
        legacy=on
        vectors=12
        limit=
        if ((number != 1)); then
            legacy=off
            vectors=2
        fi
        # The first 100 KiB of reads are free, and the firmware needs fewer. A read is
        # never cut, so the first one of the driver goes over that by at least 148 KiB.
        # The read after it waits until that is made up for, which takes longer than the case.
        if ((number == 2)) && [[ "$session" == udev-blk ]]; then
            limit=",throttling.bps-read=512,throttling.bps-read-max=102400"
        fi
        device_args+=(
            -device "pcie-root-port,id=port$number,chassis=$number,slot=$number"
            -drive "if=none,id=spare$number,format=raw,file=$disk$limit"
            -device "virtio-blk-pci,drive=spare$number,bus=port$number,serial=axiom-port$number,disable-legacy=$legacy,vectors=$vectors"
        )
    done
}

# Captures one complete frame. The status reply follows the dump and lets the
# decoder open a finished file even when QEMU takes time to draw the screen.
capture_screen() {
    capture_count=$((capture_count + 1))
    rm -f "$screen_dump"
    if ! printf 'screendump %s\ninfo status\n' "$screen_dump" >&4; then
        fail_case "could not send the screen capture command"
        return 1
    fi
    wait_for_count 'VM status:' "$capture_count" 'screendump' || return 1
    if ! target/debug/framebuffer-dump "$screen_dump" >"$screen_log" 2>&1; then
        fail_case "could not decode the screen capture"
        return 1
    fi
}

screen_has_target() {
    if [[ "$session" == framebuffer-panic ]]; then
        [[ "$(tail -n 4 "$screen_log" | sed -n '1p')" == 'KERNEL PANIC: intentional framebuffer panic' ]]
    else
        grep -aFxq 'Axiom: services: wcd started' "$screen_log"
    fi
}

drive_screen() {
    local shell_transcript="$monitor_log" capture_count=0 deadline matched=0
    local missing="shell startup missing from the decoded boot screen"
    wait_for_text '(qemu)' || return 1
    if [[ "$session" == framebuffer-panic ]]; then
        missing="panic message missing from the first reserved row"
        shell_transcript="$log"
        wait_for_text 'intentional framebuffer panic' || return 1
        shell_transcript="$monitor_log"
    fi

    deadline=$((SECONDS + step_timeout_secs))
    while ((SECONDS < deadline)); do
        sleep 1
        capture_screen || return 1
        if screen_has_target; then
            matched=1
            break
        fi
    done
    if ((!matched)); then
        fail_case "$missing"
        return 1
    fi

    if [[ "$session" == framebuffer-panic ]] && ! grep -aFxq 'test framebuffer: interrupted' "$screen_log"; then
        fail_case "the interrupted boot write is missing from the decoded screen"
        return 1
    fi
    if [[ "$(grep -aFxc 'Axiom: booted' "$screen_log")" != 1 ]]; then
        fail_case "expected exactly one boot banner on the screen"
        return 1
    fi
    if ! grep -aEq '^Axiom: memory [0-9]+ KiB usable in [0-9]+ regions, ' "$screen_log"; then
        fail_case "memory summary missing from the decoded boot screen"
        return 1
    fi
}

# Formats the BSD or GNU ps time and etime fields in seconds.
timeout_usage() {
    LC_ALL=C awk '
        function seconds(value, parts, count, total) {
            count = split(value, parts, /[-:]/)
            total = parts[count]
            if (count >= 2) total += 60 * parts[count - 1]
            if (count >= 3) total += 3600 * parts[count - 2]
            if (count >= 4) total += 86400 * parts[count - 3]
            return total
        }
        NF == 2 { printf " (used %gs of CPU time in %gs)", seconds($1), seconds($2) }
    ' "$1"
}

# Boots QEMU, drives it when needed, and records its status and any timeout.
run_qemu() {
    local image=$1 marker="$log.timed-out" pipe_base="${log%.log}"
    local serial_args=(-serial "file:$log") monitor_args=(-monitor none)
    local session_exit_args=("${exit_args[@]}")
    local monitor_base="${log%.log}.monitor" monitor_log
    local screen_dump="${log%.log}.ppm" screen_log="${log%.log}.screen.log"
    rm -f "$log" "$marker"
    if is_interactive; then
        rm -f "$pipe_base.in" "$pipe_base.out"
        mkfifo "$pipe_base.in"
        : >"$pipe_base.out"
        # Read-write, so opening the FIFO never blocks.
        exec 4<>"$pipe_base.in"
        serial_args=(-chardev "pipe,id=com1,path=$pipe_base" -serial chardev:com1)
    elif [[ "$session_drive" == screen ]]; then
        rm -f "$monitor_base.in" "$monitor_base.out" "$screen_dump" "$screen_log"
        mkfifo "$monitor_base.in"
        : >"$monitor_base.out"
        # QEMU opens both paths by name. Its output file is the monitor log.
        monitor_log="$monitor_base.out"
        exec 4<>"$monitor_base.in"
        monitor_args=(-monitor "pipe:$monitor_base")
        # Without isa-debug-exit the panic handler halts and the VGA stays live.
        session_exit_args=()
        if [[ "$session" == framebuffer-boot ]]; then
            serial_args=(-serial none)
        else
            : >"$log"
        fi
    fi
    data_disk_args=()
    case "$session_disk" in
        linux-*)
            local fixture_status=0
            attach_data_disk "$image" || fixture_status=$?
            if ((fixture_status != 0)); then
                stop_background
                if [[ "$session_disk" == linux-applets ]] && ((fixture_status == 3)); then
                    fail_case "BusyBox fixture unavailable"
                else
                    fail_case "could not prepare Linux fixture disk (status $fixture_status)"
                fi
                return 0
            fi
            ;;
        -) ;;
        *) attach_data_disk "$image" ;;
    esac
    prepare_firmware_vars "target/test-${log_arch}ovmf-vars-$session.fd"
    prepare_boot_drive "$arch" "$image"

    # The network sessions get a VirtIO NIC whose only neighbor is netpeer,
    # over QEMU's dgram netdev on 127.0.0.1.
    net_args=()
    if has_network; then
        start_netpeer
    fi

    # Every session sees the same date, and its RTC follows QEMU's virtual
    # clock like the kernel's ticks, not the host's.
    local cpu_args=("${qemu_cpu_args[@]}") topology_args=()
    if [[ "$arch" == x86_64 ]]; then
        local cpus
        case "$session" in
            cpu-start | smp-ipc | smp-files) cpus=1 ;;
            # These fixtures observe the state between actions before a waiter can run.
            futex | timers | user-copy) cpus=1 ;;
            # This fixture inspects parked waiters and batches two interrupt counts.
            udev-set) cpus=1 ;;
            # These fixtures count individual turns between groups of a memory change.
            mem-negative | mem-objects | stop) cpus=1 ;;
            # Two programs switch on one CPU and the test reads its saved vector state.
            fpu-preempt | fpu-preempt-2) cpus=1 ;;
            # The creator inspects initial child memory in its thread-start return hook.
            delegate-spawn) cpus=1 ;;
            # `tickets-stop-smp` runs the same kernel with four CPUs.
            tickets-stop) cpus=1 ;;
            # The debug breakpoint is set in the boot CPU's registers.
            exceptions-9) cpus=1 ;;
            cpu-start-2 | cpu-start-5 | cpu-start-7 | cpu-start-8 | cpu-start-9 | cpu-start-1[0-3] | cpu-start-no-frame | udev-negative | serial-input) cpus=2 ;;
            cpu-start-6 | serial-input-2) cpus=3 ;;
            smp-lock-15) cpus=3 ;;
            tickets-stop-smp | delegate-smp | futex-2 | timers-2 | udev-set-2) cpus=4 ;;
            cpu-start-late-3) cpus=6 ;;
            cpu-start-3) cpus=8 ;;
            smp-unmap-8) cpus=8 ;;
            cpu-start-4) cpus=9 ;;
            cpu-start-late) cpus=4 ;;
            smp | smp-ipc-2 | smp-files-2 | smp-stress | smp-unmap-9 | udev-negative-2) cpus=4 ;;
            cpu-start-late-2) cpus=5 ;;
            *) cpus="${AXIOM_CPUS:-4}" ;;
        esac
        resolve_cpu_topology "$cpus"
        topology_args=("${qemu_topology_args[@]}")
    fi
    local device_args=()
    if [[ "$session" == apic ]]; then
        device_args=(-nic none -device edu -device e1000e)
    elif [[ "$session" == device-reset || "$session" == udev-* || "$session" == cpu-start-7 ]]; then
        attach_port_disks
    fi
    if [[ "$session" == udev-negative ]]; then
        # The first one has a reset and MSI-X, and says that it is one of several
        # functions. The second one sits on the root bus and has no reset.
        device_args+=(
            -device "pcie-root-port,id=port3,chassis=3,slot=3"
            -device "virtio-rng-pci,bus=port3,multifunction=on"
            -device "virtio-rng-pci,disable-legacy=on"
        )
    fi
    if [[ "$session_cpu" != - ]]; then
        cpu_args=(-cpu "$session_cpu")
    fi
    "$qemu" \
        "${qemu_machine_args[@]}" \
        ${topology_args[@]+"${topology_args[@]}"} \
        "${cpu_args[@]}" \
        -rtc base=2024-02-29T12:00:00,clock=vm \
        "${firmware_vars_args[@]}" \
        "${boot_drive_args[@]}" \
        ${data_disk_args[@]+"${data_disk_args[@]}"} \
        ${net_args[@]+"${net_args[@]}"} \
        ${device_args[@]+"${device_args[@]}"} \
        -display none \
        "${monitor_args[@]}" \
        "${serial_args[@]}" \
        ${session_exit_args[@]+"${session_exit_args[@]}"} \
        </dev/null &
    qemu_pid=$!
    (
        local usage watchdog_cancelled=0
        sleep "$timeout_secs"
        usage="$(LC_ALL=C ps -p "$qemu_pid" -o time= -o etime= 2>/dev/null || true)"
        # The waiting shell can cancel the watchdog as soon as QEMU exits.
        # Finish publishing the sample if the signal successfully reached it.
        trap 'watchdog_cancelled=1' TERM
        if ! kill "$qemu_pid" 2>/dev/null; then
            exit 0
        fi
        printf '%s\n' "$usage" >"$marker"
        trap 'exit 0' TERM
        if ((watchdog_cancelled)); then
            exit 0
        fi

        # QEMU handles SIGTERM in its main loop, which a stuck device write
        # can block for good.
        sleep 5
        kill -KILL "$qemu_pid" 2>/dev/null
    ) >/dev/null 2>&1 &
    watchdog_pid=$!

    if is_interactive; then
        shell_transcript="$pipe_base.out"
        drive_guest
    elif [[ "$session_drive" == screen ]]; then
        drive_screen || true
        if kill -0 "$qemu_pid" 2>/dev/null; then
            printf 'quit\n' >&4
        fi
    fi

    status=0
    wait "$qemu_pid" || status=$?
    qemu_pid=""
    stop_background
    if [[ -n "$peer_pid" ]]; then
        stop_netpeer
    fi
    if is_interactive; then
        exec 4>&-
        mv "$pipe_base.out" "$log"
        rm -f "$pipe_base.in"
    elif [[ "$session_drive" == screen ]]; then
        exec 4>&-
        mv "$monitor_log" "$monitor_base.log"
        rm -f "$monitor_base.in"
    fi
    timed_out=0
    timeout_details=""
    if [[ -f "$marker" ]]; then
        timed_out=1
        timeout_details="$(timeout_usage "$marker")"
        rm -f "$marker"
    fi
}

# Waits until the transcript holds at least $1 prompts. $2 names the step.
wait_for_prompts() {
    local want=$1 tries=$((step_timeout_secs * 10)) have
    while ((tries-- > 0)); do
        have="$(grep -a -o -F "$shell_prompt" "$shell_transcript" | wc -l | tr -d ' ')"
        if ((have >= want)); then
            return 0
        fi
        if ! kill -0 "$qemu_pid" 2>/dev/null; then
            fail_case "QEMU exited while waiting for prompt $want (after $2)"
            return 1
        fi
        sleep 0.1
    done
    fail_case "no prompt $want within ${step_timeout_secs}s (after $2)"
    kill "$qemu_pid" 2>/dev/null || true
    return 1
}

# Waits until the transcript contains the fixed string $1.
wait_for_text() {
    local tries=$((step_timeout_secs * 10))
    while ((tries-- > 0)); do
        if grep -a -q -F -- "$1" "$shell_transcript"; then
            return 0
        fi
        if ! kill -0 "$qemu_pid" 2>/dev/null; then
            fail_case "QEMU exited while waiting for '$1'"
            return 1
        fi
        sleep 0.1
    done
    fail_case "'$1' did not appear within ${step_timeout_secs}s"
    kill "$qemu_pid" 2>/dev/null || true
    return 1
}

# The scripted session. Each step is a printf %b string sent after the
# previous prompt, or `@text`: wait for text that the shell prints on its
# own, followed by a new prompt (the `usermode` child's exit report).
# `check_case` verifies the transcript afterwards.
readonly shell_steps=(
    'help\r'
    'echo hello\r'
    'echx\bo fixed\r'
    'echo deletedX\x7f\r'
    '\r'
    "$(printf '%*s' 200 '' | tr ' ' a)\\r"
    'echo after\r'
    'echo crlf\r\n'
    'frobnicate\r'
    'mem\r'
    'uptime\r'
    'objects\r'
    'devices\r'
    'sector 1\r'
    'sector 99999\r'
    'sector x\r'
    'usermode\r'
    'usermode nosuch\r'
    'usermode hello\r'
    '@usermode: exited with'
    'clear\r'
)
# The boot prompt plus one per step (including `@` steps); `reboot` does not
# prompt.
readonly shell_expected_prompts=$((1 + ${#shell_steps[@]}))

drive_shell() {
    local step prompts=1
    wait_for_prompts "$prompts" "boot" || return 0
    for step in "${shell_steps[@]}"; do
        if [[ "$step" == @* ]]; then
            wait_for_text "${step#@}" || return 0
        else
            printf '%b' "$step" >&4
        fi
        prompts=$((prompts + 1))
        wait_for_prompts "$prompts" "$step" || return 0
    done
    printf '%b' 'reboot\r' >&4
}

# The input case: send the reader its line once it reports itself blocked,
# then drive the shell that ran beside it.
drive_input() {
    wait_for_text "input: reader blocked" || return 0
    printf 'xyz\n' >&4
    wait_for_text "test input: reader received" || return 0
    printf 'echo shell\r' >&4
    wait_for_prompts 2 "echo shell" || return 0
    printf 'reboot\r' >&4
}

drive_apic() {
    wait_for_text "test apic: waiting for COM1" || return 0
    printf 'route\n' >&4
}

# For a case that boots once for each step: the first boot does step 1, and
# `CASE-N` does step N. A step is one character, so a, b, and so on follow 9.
drive_step() {
    local step=1 letters=abcdefghijklm
    if [[ "$session" != "$case" ]]; then
        step="${session##*-}"
    fi
    if ((step > 9)); then
        step="${letters:step-10:1}"
    fi
    wait_for_text "test $case: which step?" || return 0
    printf '%s' "$step" >&4
}

# Waits until the transcript holds at least $2 copies of the fixed string
# $1. $3 names the step.
wait_for_count() {
    local text=$1 want=$2 tries=$((step_timeout_secs * 10)) have
    while ((tries-- > 0)); do
        have="$(grep -a -o -F -- "$text" "$shell_transcript" | wc -l | tr -d ' ')"
        if ((have >= want)); then
            return 0
        fi
        if ! kill -0 "$qemu_pid" 2>/dev/null; then
            fail_case "QEMU exited while waiting for '$text' #$want (after $3)"
            return 1
        fi
        sleep 0.1
    done
    fail_case "no '$text' #$want within ${step_timeout_secs}s (after $3)"
    kill "$qemu_pid" 2>/dev/null || true
    return 1
}

# The userland session. `k:LINE` is sent to the kernel shell and waits for
# its next prompt; `u:LINE` is sent to the user shell (`sh`) and waits for
# its next prompt; `x:LINE` is `exit` in the user shell: it waits for the
# kernel shell's exit report and prompt. `usermode sh` prints a kernel
# prompt and then the user shell's first prompt.
# `o:TEXT` sends `objects` until TEXT appears. A boot service creates its last
# objects after the kernel has reported its start.
readonly userland_steps=(
    'o:; 14 objects live'
    'k:mem'
    's:usermode sh'
    'u:mkdir /notes'
    'u:write /notes/hello.txt hello'
    'u:cat /notes/hello.txt'
    'u:ls /notes'
    'u:stat /notes/hello.txt'
    'u:ls'
    'u:hello'
    'u:date'
    'u:date now'
    'u:crash'
    'u:frobnicate'
    'u:cat /notes/missing.txt'
    'u:mkdir /notes'
    'x:exit'
    'k:objects'
    'k:mem'
    's:usermode sh'
    'u:cat /notes/hello.txt'
    'x:exit'
)

# The FAT32 volume through `sh`: listing, reading, stat, and refused writes.
readonly disk_steps=(
    's:usermode sh'
    'u:ls /disk'
    'u:cat /disk/hello.txt'
    'u:stat /disk/big.bin'
    'u:ls /disk/notes'
    'u:cat /disk/notes/todo.txt'
    'u:cat /disk/DOCS/Deep/PATH.TXT'
    'u:stat /disk'
    'u:cat /disk/missing.txt'
    'u:write /disk/new.txt hi'
    'u:mkdir /disk/new'
    'u:ls'
    'x:exit'
)

# Boot 1: create, write, and remove on the volume through `sh`, then
# `sync`; the kernel shell's `reboot` ends the boot.
readonly persist_steps=(
    's:usermode sh'
    'u:write /disk/notes/hello.txt hello'
    'u:write /disk/notes/MixedCase.md mixed case'
    'u:cat /disk/notes/hello.txt'
    'u:ls /disk/notes'
    'u:rm /disk/README.TXT'
    'u:mkdir /disk/made'
    'u:rmdir /disk/made'
    'u:rmdir /disk/notes'
    'u:rm /disk/missing.txt'
    'u:sync'
    'x:exit'
)

# Boot 2: the same disk, remounted after the reboot.
readonly persist_reboot_steps=(
    's:usermode sh'
    'u:cat /disk/notes/hello.txt'
    'u:ls /disk/notes'
    'u:stat /disk/notes/MixedCase.md'
    'u:ls /disk'
    'x:exit'
)

# The volume `fat-write` left unclean: readable, and refusing writes.
readonly unclean_steps=(
    's:usermode sh'
    'u:cat /disk/notes/hello.txt'
    'u:ls /disk/notes'
    'u:write /disk/notes/new.txt hi'
    'u:sync'
    'x:exit'
)

# Boot 1: edit a file on the disk with raw keys
# (End, typing, Ctrl-S), then add a change and quit without saving it,
# which takes a second Ctrl-Q.
readonly editor_steps=(
    's:usermode sh'
    'r:Ctrl-Q quit>>edit /disk/notes/todo.txt\r'
    'r:line 1, column 23>>\x1b[F persisted'
    'r:saved 23 bytes to /disk/notes/todo.txt>>\x13'
    'r:line 1, column 24>>!'
    'r:unsaved changes>>\x11'
    'q:\x11'
    'u:cat /disk/notes/todo.txt'
    'u:ls /disk/notes'
    'x:exit'
)

# The service through `sh`: `wc` connects to the boot service, sends
# it a file over its own channel, and prints the answer; the kernel shell's
# object counts before and after.
readonly service_steps=(
    'o:; 14 objects live'
    's:usermode sh'
    'u:wc /disk/notes/todo.txt'
    'u:wc /disk/big.bin'
    'u:wc /disk'
    'u:wc /disk/nope.txt'
    'u:wc'
    'x:exit'
    'k:objects'
)

# `ping` through `sh`: the network service in slot 3 reaches netpeer,
# and the host behind it as router; the kernel shell's
# object counts before and after.
readonly ping_steps=(
    'o:; 25 objects live'
    's:usermode sh'
    'u:ping 10.0.2.2'
    'u:ping 10.0.2.3 1'
    'u:ping 192.0.2.80 1'
    'u:ping 10.0.2.255'
    'u:ping nowhere'
    'u:ping 10.0.2.2 11'
    'u:net'
    'u:host peer.axiom.test'
    'u:host peer.axiom.test'
    'u:host nope.axiom.test'
    'u:host bad..name'
    'u:nc peer.axiom.test 7 hello over tcp'
    'u:nc 10.0.2.2 9999'
    'u:fetch http://peer.axiom.test/small.txt'
    'u:fetch https://peer.axiom.test/small.txt'
    'u:fetch http://far.axiom.test/small.txt'
    'x:exit'
    'k:objects'
)

# Boot 2: the edit survived the reboot.
readonly editor_reboot_steps=(
    's:usermode sh'
    'u:cat /disk/notes/todo.txt'
    'x:exit'
)

# Drives a session: each argument is a step as described above. Besides
# `k:`, `s:`, `u:`, and `x:`, `r:TEXT>>KEYS` sends raw keys and waits for
# TEXT, and `q:KEYS` sends raw keys that end a program run from `sh`.
drive_session() {
    local step kind line kernel=1 user=0 exits=0
    wait_for_count "$shell_prompt" "$kernel" "boot" || return 0
    for step in "$@"; do
        kind="${step%%:*}"
        line="${step#*:}"
        case "$kind" in
            r | q | o) ;;
            *) printf '%s\r' "$line" >&4 ;;
        esac
        case "$kind" in
            r)
                # Raw keys (printf %b), then wait for TEXT to appear once
                # more than it already has: `r:TEXT>>KEYS`.
                local text="${line%%>>*}" keys="${line#*>>}" have
                have="$(grep -a -o -F -- "$text" "$shell_transcript" | wc -l | tr -d ' ' || true)"
                printf '%b' "$keys" >&4
                wait_for_count "$text" $((have + 1)) "$keys" || return 0
                ;;
            q)
                # Raw keys that end a program run from `sh`: wait for its
                # next prompt.
                printf '%b' "$line" >&4
                user=$((user + 1))
                wait_for_count "axiom$ " "$user" "$line" || return 0
                ;;
            k)
                kernel=$((kernel + 1))
                wait_for_count "$shell_prompt" "$kernel" "$line" || return 0
                ;;
            o)
                local tries=$((step_timeout_secs * 10))
                until grep -a -q -F -- "$line" "$shell_transcript"; do
                    if ((tries-- == 0)); then
                        fail_case "no '$line' within ${step_timeout_secs}s"
                        kill "$qemu_pid" 2>/dev/null || true
                        return 0
                    fi
                    printf 'objects\r' >&4
                    kernel=$((kernel + 1))
                    wait_for_count "$shell_prompt" "$kernel" "objects" || return 0
                    sleep 0.1
                done
                ;;
            s)
                kernel=$((kernel + 1))
                user=$((user + 1))
                wait_for_count "$shell_prompt" "$kernel" "$line" || return 0
                wait_for_count "axiom$ " "$user" "$line" || return 0
                ;;
            u)
                user=$((user + 1))
                wait_for_count "axiom$ " "$user" "$line" || return 0
                ;;
            x)
                kernel=$((kernel + 1))
                exits=$((exits + 1))
                wait_for_count "usermode: exited with 0" "$exits" "$line" || return 0
                wait_for_count "$shell_prompt" "$kernel" "$line" || return 0
                ;;
        esac
    done
    printf 'reboot\r' >&4
}

# expect_next ERE NEXT: the line after the first line matching ERE is
# exactly NEXT (lines listed after it, one per argument).
expect_next() {
    local anchor=$1 expected
    shift
    expected="$(printf '%s\n' "$@")"
    local actual
    actual="$(clean_log | grep -a -A "$#" -E -- "$anchor" | head -n "$(($# + 1))" | tail -n "$#" || true)"
    if [[ "$actual" != "$expected" ]]; then
        fail_case "after '$anchor': expected [${expected//$'\n'/ }], found [${actual//$'\n'/ }]"
    fi
}

# expect_peer_lines REGEX N: netpeer's log for the session has exactly N
# whole lines matching REGEX.
expect_peer_lines() {
    local count
    count="$(grep -c -x -E -- "$1" "target/test-netpeer-$session.log" 2>/dev/null || true)"
    if [[ "${count:-0}" != "$2" ]]; then
        fail_case "netpeer: expected $2 line(s) matching '$1', found ${count:-0}"
    fi
}

# expect_peer_seen REGEX: netpeer's log has at least one whole line
# matching REGEX (for counts that depend on timing).
expect_peer_seen() {
    if ! grep -q -x -E -- "$1" "target/test-netpeer-$session.log" 2>/dev/null; then
        fail_case "netpeer: no line matching '$1'"
    fi
}

# expect_clean_peer: the guest sent netpeer nothing it could not parse,
# nothing of another EtherType, and no reply to a malformed frame.
expect_clean_peer() {
    expect_peer_lines 'other .*' 0
    expect_peer_lines 'bad .*' 0
    expect_peer_lines 'unexpected .*' 0
}

case_failed=0
first_failure=""
fail_case() {
    echo "FAIL [$case]: $*" >&2
    case_failed=1
    if [[ -z "$first_failure" ]]; then
        first_failure="$*"
    fi
}

clean_log() {
    tr -d '\r' <"$log" 2>/dev/null || true
}

expect_status() {
    if ((status != $1)); then
        fail_case "QEMU exit status $status (expected $1)"
    fi
}

# expect_seen TEXT...: each fixed TEXT appears somewhere in the log (full-
# screen programs repeat their status line, so counts vary).
expect_seen() {
    local text
    for text in "$@"; do
        if ! clean_log | grep -a -q -F -- "$text"; then
            fail_case "the log lacks '$text'"
        fi
    done
}

# expect_lines ERE COUNT: exactly COUNT serial lines match the ERE.
expect_lines() {
    local count
    count="$(clean_log | grep -a -c -E -- "$1" || true)"
    if ((count != $2)); then
        fail_case "expected $2 line(s) matching '$1', found $count"
    fi
}

# first_line ERE: prints the line number of the first match, or 0.
first_line() {
    local line
    line="$(clean_log | grep -a -n -E -- "$1" | head -n 1 | cut -d: -f1)"
    echo "${line:-0}"
}

# host_check WORD: the host runs the kernel's structural check on the
# session's data disk, which must pass with the volume WORD (clean or
# unclean).
host_check() {
    local report
    if ! report="$(cargo run -q -p mkfatdisk -- --check "target/test-disk-$case.img" 2>&1)"; then
        fail_case "the host check failed: $report"
    elif ! grep -q -E -- "^ok: .*, 0 lost, $1$" <<<"$report"; then
        fail_case "the host check found the volume not $1: $report"
    fi
}

# host_lists LINE...: the host's listing of the session's data disk
# (fatfs, independent of the kernel) has each line prefix, exact case.
host_lists() {
    local host line
    host="$(cargo run -q -p mkfatdisk -- --list "target/test-disk-$case.img" 2>&1 || true)"
    for line in "$@"; do
        if ! grep -q -F -x -- "$line" <<<"$(cut -d' ' -f1-2 <<<"$host")"; then
            fail_case "the host listing lacks '$line'"
        fi
    done
}

# The files that the client of udev-driver has copied, as the host finds them: the
# original, the copy on the same volume, and the one on the disk of the driver.
host_compares_copies() {
    local volume="target/test-disk-$case.img" copies="target/test-copies"
    rm -rf "$copies"
    mkdir "$copies"
    if ! cargo run -q -p mkfatdisk -- --read "$volume" big.bin >"$copies/original" ||
        ! cargo run -q -p mkfatdisk -- --read "$volume" copy.bin >"$copies/copy" ||
        ! dd if=target/test-port-disk-1.img of="$copies/sectors" \
            bs=512 skip=1024 count=196 2>/dev/null; then
        fail_case "the host cannot read the copies"
        return
    fi

    local size
    size="$(wc -c <"$copies/original")"
    if ((size != 100000)); then
        fail_case "the original file has $size bytes"
    elif ! cmp "$copies/original" "$copies/copy"; then
        fail_case "the copy on the volume is another file"
    elif ! head -c "$size" "$copies/sectors" | cmp "$copies/original" -; then
        fail_case "the disk of the driver has another file"
    fi
    rm -rf "$copies"
}

# Whether the images are release builds.
is_release() {
    [[ " ${build_args[*]+${build_args[*]}} " == *" --release "* ]]
}

# expect_one_panic ERE: the kernel panics once, with a message that matches.
expect_one_panic() {
    expect_status "$status_failure"
    expect_lines 'KERNEL PANIC' 1
    expect_lines "KERNEL PANIC at .+: $1\$" 1
}

# expect_lock_panic ERE: a debug kernel panics once with a message that matches,
# and a release kernel, which has no checker, goes on.
expect_lock_panic() {
    if is_release; then
        expect_status "$status_success"
        expect_lines 'KERNEL PANIC' 0
        expect_lines '^test smp-lock: went on$' 1
    else
        expect_one_panic "$1"
        expect_lines '^test smp-lock: went on$' 0
    fi
}

# What the kernel says when it drops a reference to an object that is gone.
lost_reference='objects: (release of|giving back a reference to) .* failed: '

check_case() {
    # A reference that is dropped twice may show only here.
    expect_lines "$lost_reference" 0
    if [[ "$session" == framebuffer-boot ]]; then
        expect_status 0
        return
    fi
    expect_lines '^Axiom: booted$' 1
    if [[ "$arch" == aarch64 ]]; then
        local diagnostic="" diagnostic_line banner_line
        case "$session" in
            breakpoint) diagnostic='^EXCEPTION: BREAKPOINT at ' ;;
            panic) diagnostic='^KERNEL PANIC at ' ;;
        esac
        if [[ -n "$diagnostic" ]]; then
            diagnostic_line="$(first_line "$diagnostic")"
            banner_line="$(first_line '^Axiom: booted$')"
            if ((diagnostic_line > 0 && diagnostic_line < banner_line)); then
                fail_case "kernel diagnostic came before the boot banner"
            fi
        fi
    fi
    case "$session" in
        boot)
            expect_status "$status_success"
            if [[ "$arch" == x86_64 ]]; then
                expect_lines '^Axiom: devices: no IOMMU in use, drivers are trusted with all memory$' 1
            fi
            ;;
        apic)
            expect_status "$status_success"
            expect_lines '^test apic: takeover drained one in-service and four pending vectors$' 1
            expect_lines '^test apic: reference rates [0-9]+ and [0-9]+ Hz$' 1
            expect_lines '^test apic: timer rate verified$' 1
            expect_lines '^test apic: COM1 line received$' 1
            expect_lines '^test apic: EDU MSI delivered and disabled$' 1
            expect_lines '^test apic: e1000e MSI-X pending and delivered$' 1
            expect_lines '^test apic: message vector ownership verified$' 1
            ;;
        apic-pit)
            expect_status "$status_success"
            expect_lines '^test apic: timer rate verified$' 1
            ;;
        apic-no-reference)
            expect_status "$status_failure"
            expect_lines '^KERNEL PANIC at .+: interrupt setup failed: NoClockReference$' 1
            ;;
        apic-no-acpi)
            expect_status "$status_failure"
            expect_lines '^KERNEL PANIC at .+: interrupt setup failed: NoAcpiRoot$' 1
            ;;
        cpu-start | cpu-start-[2-4])
            local active="$qemu_cpus" skipped=0
            if ((active == 9)); then
                active=8
                skipped=1
            fi
            expect_status "$status_success"
            expect_lines "^Axiom: CPUs: $qemu_cpus entries, $active up, $skipped skipped$" 1
            expect_lines "^Axiom: CPU [1-7] APIC [0-9]+: up$" "$((active - 1))"
            expect_lines "^cpu-start: $active CPUs, startup frames returned, nudges seen$" 1
            if [[ "$session" == cpu-start-2 ]]; then
                expect_lines '^cpu-start: the secondary timer did not advance the system clock$' 1
            fi
            ;;
        cpu-start-5)
            expect_one_panic 'cpu-start: panic on the boot CPU'
            expect_lines '^cpu-start: CPU 0 halted 1 peers$' 1
            expect_lines 'did not halt' 0
            ;;
        cpu-start-6)
            expect_one_panic 'cpu-start: panic on a secondary CPU'
            expect_lines '^cpu-start: CPU 1 halted 2 peers$' 1
            expect_lines 'did not halt|waiting writer returned' 0
            expect_lines '^cpu-start: queued before panic one$' 1
            expect_lines '^cpu-start: queued before panic two$' 1
            expect_lines '^Axiom: dropped 2 console lines$' 1
            expect_lines '^cpu-start: pending record ([0-9]|1[0-3])$' 14
            expect_lines '^cpu-start: pending record 1[45]$' 0
            if (( $(first_line '^cpu-start: queued before panic two$') >= $(first_line 'KERNEL PANIC') )); then
                fail_case 'the panic report preceded the queued lines'
            fi
            ;;
        cpu-start-7)
            expect_status 0
            expect_lines '^cpu-start: idle and wait lookups completed while a secondary CPU held PCI$' 1
            expect_lines '^cpu-start: releasing the PCI holder after two stop shots$' 1
            expect_lines '^cpu-start: CPU 0 halted 1 peers$' 1
            expect_lines '^udev-restart: before the reset: Running disk, bus mastering off$' 1
            expect_lines '^udev-restart: before the reset: Stuck disk, bus mastering off$' 1
            expect_lines '^udev-restart: before the reset: Kernel disk, bus mastering on$' 1
            expect_lines 'did not halt|KERNEL PANIC|reboot: /disk sync failed' 0
            host_check clean
            ;;
        cpu-start-8)
            expect_one_panic 'cpu-start: simultaneous panic'
            expect_lines 'did not halt' 0
            ;;
        cpu-start-9)
            expect_status 0
            expect_lines '^cpu-start: CPU 0 halted 1 peers$' 1
            expect_lines 'did not halt|KERNEL PANIC' 0
            ;;
        cpu-start-10)
            expect_status 0
            expect_lines '^cpu-start: waiting for the final stop NMI handler$' 1
            expect_lines '^cpu-start: all 100 reboot shots elapsed$' 1
            expect_lines '^Axiom: CPU 1 did not halt$' 1
            expect_lines 'reboot stopped|KERNEL PANIC' 0
            ;;
        cpu-start-11)
            expect_one_panic 'cpu-start: panic on the reboot owner'
            ;;
        cpu-start-12)
            expect_status "$status_success"
            expect_lines '^cpu-start: holding the final ICR write pending$' 1
            expect_lines '^cpu-start: all 100 reboot shots elapsed$' 1
            expect_lines '^Axiom: CPU 1 did not halt$' 1
            expect_lines '^Axiom: reboot stopped before device shutdown: could not send a stop NMI$' 1
            ;;
        cpu-start-13)
            expect_one_panic 'cpu-start: panic at the last halt check'
            expect_lines '^cpu-start: CPU 0 halted 1 peers$' 1
            expect_lines 'did not halt' 0
            ;;
        cpu-start-late-2)
            expect_one_panic 'cpu-start: panic while a CPU is starting'
            expect_lines '^cpu-start: starting CPU refused during halt$' 1
            expect_lines 'did not halt' 0
            ;;
        cpu-start-late)
            expect_status "$status_success"
            expect_lines '^Axiom: CPU 1 APIC [0-9]+: no report$' 1
            expect_lines '^Axiom: CPU 2 APIC [0-9]+: differs \(MXCSR\)$' 1
            expect_lines '^Axiom: CPU 3 APIC [0-9]+: up$' 1
            expect_lines '^Axiom: CPUs: 4 entries, 2 up, 2 skipped$' 1
            expect_lines '^cpu-start: late CPU refused before its stack, startup frames retained$' 1
            ;;
        cpu-start-late-3)
            expect_status "$status_success"
            expect_lines '^Axiom: CPU 1 APIC [0-9]+: differs \(APIC version\)$' 1
            expect_lines '^Axiom: CPU 2 APIC [0-9]+: differs \(MXCSR\)$' 1
            expect_lines '^Axiom: CPU 3 APIC [0-9]+: differs \(features\)$' 1
            expect_lines '^Axiom: CPUs: 6 entries, 3 up, 3 skipped$' 1
            expect_lines '^cpu-start: only differences, startup frames returned$' 1
            ;;
        cpu-start-no-frame)
            expect_status "$status_success"
            expect_lines '^Axiom: CPUs: startup frames unavailable$' 1
            expect_lines '^Axiom: CPUs: 2 entries, 1 up, 1 skipped$' 1
            expect_lines '^cpu-start: no CPU started without a low frame$' 1
            ;;
        smp-lock)
            expect_status "$status_success"
            expect_lines '^test smp-lock: went on$' 1
            # A debug kernel also checks ownership, handlers, and object owners.
            if is_release; then
                expect_lines '^smp-lock: .* ok$' 2
            else
                expect_lines '^smp-lock: .* ok$' 6
                expect_lines '^smp-lock: 1024 distinct owners under OBJECTS, released out of order ok$' 1
            fi
            ;;
        smp-lock-2) expect_lock_panic 'lock Memory asked for while this CPU holds Test \(A6\)' ;;
        smp-lock-3) expect_lock_panic 'lock Scheduler asked for while this CPU holds Test \(A6\)' ;;
        smp-lock-4) expect_lock_panic 'lock Test held at a park \(S2\)' ;;
        smp-lock-5) expect_lock_panic 'lock Test held at a switch \(S2\)' ;;
        smp-lock-6) expect_lock_panic 'lock Test held at the return to user mode \(S2\)' ;;
        smp-lock-7) expect_lock_panic 'a handler asks for lock Test \(I3\)' ;;
        smp-lock-8) expect_lock_panic 'a handler asks for lock Test while this CPU holds Console \(I3\)' ;;
        smp-lock-9) expect_lock_panic 'lock Test asked for while this CPU holds Test \(A6\)' ;;
        smp-lock-10) expect_lock_panic 'lock InterruptSource asked for with interrupts on \(I3\)' ;;
        smp-lock-11) expect_lock_panic 'lock InterruptSource released with interrupts on \(I3\)' ;;
        smp-lock-12)
            expect_one_panic 'unexpected interrupt vector 239'
            expect_lines '^test smp-lock: went on$' 0
            ;;
        smp-lock-13) expect_lock_panic 'lock Test held at access confirmation \(S2\)' ;;
        smp-lock-14) expect_lock_panic 'access confirmation with interrupts off \(S2\)' ;;
        smp-lock-15)
            expect_status "$status_success"
            expect_lines 'KERNEL PANIC' 0
            expect_lines '^smp-lock: two queued CPUs take the lock first in all 1000 rounds$' 1
            ;;
        smp-lock-16|smp-lock-17) expect_lock_panic 'lock Pair asked for while this CPU holds Pair \(A6\)' ;;
        smp-lock-18) expect_lock_panic 'lock Pair asked for while this CPU holds Set \(A6\)' ;;
        smp-lock-19) expect_lock_panic 'lock Objects released while this CPU holds several Pair locks \(A6\)' ;;
        smp-lock-20) expect_lock_panic 'lock Process asked for while this CPU holds Space \(A6\)' ;;
        smp-lock-21) expect_lock_panic 'lock Space asked for while this CPU holds Pair \(A6\)' ;;
        smp-lock-22) expect_lock_panic 'lock Test asked for while this CPU holds Test \(A6\)' ;;
        cpu-data)
            expect_status "$status_success"
            expect_lines 'KERNEL PANIC' 0
            expect_lines '^cpu-data: .* ok$' 2
            expect_lines '^test cpu-data: 2 checks passed$' 1
            ;;
        cpu-data-2) expect_one_panic 'EXCEPTION: PAGE FAULT accessing 0x[0-9a-f]+, error PageFaultErrorCode\(PROTECTION_VIOLATION \| CAUSED_BY_WRITE\), .*' ;;
        cpu-data-3) expect_one_panic 'EXCEPTION: NMI' ;;
        cpu-data-4)
            expect_one_panic 'EXCEPTION: DOUBLE FAULT, .*'
            expect_lines '^cpu-data: an NMI leaves the stack of a double fault alone ok$' 1
            ;;
        exceptions)
            expect_status "$status_success"
            expect_lines 'KERNEL PANIC' 0
            expect_lines '^exceptions: .* ok$' 34
            expect_lines '^test exceptions: 34 checks passed$' 1
            expect_lines '^Axiom: fault in .*thread [0-9]+ "recoverable" .*' 0
            ;;
        exceptions-10)
            expect_status "$status_success"
            expect_lines 'KERNEL PANIC' 0
            expect_lines '^fault-negative: .* ok$' 16
            expect_lines '^test fault-negative: 16 checks passed$' 1
            ;;
        exceptions-2) expect_one_panic 'EXCEPTION: GENERAL PROTECTION, error 0xfff8, .*' ;;
        exceptions-3) expect_one_panic 'EXCEPTION: DEBUG, error 0x0, .*' ;;
        exceptions-4) expect_one_panic 'EXCEPTION: MACHINE CHECK, .*' ;;
        exceptions-5) expect_one_panic 'EXCEPTION: NMI' ;;
        # The address is in the page of the test programs.
        exceptions-6) expect_one_panic 'EXCEPTION: MACHINE CHECK, ip 0x8000400[0-9a-f]{3}, .*' ;;
        exceptions-7) expect_one_panic 'EXCEPTION: DOUBLE FAULT, ip 0x8000400[0-9a-f]{3}, .*' ;;
        exceptions-8) expect_one_panic 'a return to ring 3 from an emergency stack \(E10\)' ;;
        exceptions-9) expect_one_panic 'EXCEPTION: DEBUG, error 0x0, .*' ;;
        smp)
            expect_status "$status_success"
            expect_lines 'KERNEL PANIC' 0
            expect_lines '^Axiom: CPUs: 4 entries, 4 up, 0 skipped$' 1
            expect_lines '^smp: .* ok$' 12
            expect_lines '^test smp: 12 checks passed$' 1
            ;;
        smp-files | smp-files-2)
            local checks=32
            if [[ "$session" == smp-files-2 ]]; then
                checks=5
            fi
            expect_status 0
            expect_lines 'KERNEL PANIC' 0
            expect_lines '^smp-files: .* ok$' "$checks"
            expect_lines "^test smp-files: $checks checks passed$" 1
            expect_lines '^rebooting$' 1
            host_lists '/reboot.txt 6'
            host_check clean
            ;;
        smp-holds)
            expect_status "$status_success"
            expect_lines 'KERNEL PANIC' 0
            expect_lines '^smp-holds: written after the end$' 1
            expect_lines '^smp-holds: .* ok$' 27
            expect_lines '^test smp-holds: 27 checks passed$' 1
            ;;
        smp-ipc)
            expect_status "$status_success"
            expect_lines 'KERNEL PANIC' 0
            expect_lines '^smp-ipc: .* ok$' 32
            expect_lines '^test smp-ipc: 32 checks passed$' 1
            ;;
        smp-ipc-2)
            expect_status "$status_success"
            expect_lines 'KERNEL PANIC' 0
            expect_lines '^smp-ipc: .* ok$' 34
            expect_lines '^test smp-ipc: 34 checks passed$' 1
            ;;
        smp-stress)
            expect_status "$status_success"
            expect_lines 'KERNEL PANIC' 0
            expect_lines '^Axiom: CPUs: 4 entries, 4 up, 0 skipped$' 1
            expect_lines '^smp-stress: seed 0x[0-9a-f]{16}$' 1
            expect_lines '^smp-stress: worker CPUs [2-4]$' 1
            expect_lines '^test smp-stress: 4 checks passed$' 1
            ;;
        smp-unmap)
            expect_status "$status_success"
            expect_lines 'KERNEL PANIC' 0
            expect_lines '^smp-unmap: .* ok$' 39
            expect_lines '^test smp-unmap: 39 checks passed$' 1
            ;;
        smp-unmap-2) expect_one_panic 'the page tables at 0x[0-9a-f]+ allow UserAccess \{ writable: true, executable: false \} at 0x[0-9a-f]+, whose record is Some\(ReadOnly\) \(P3\)' ;;
        smp-unmap-3) expect_one_panic 'the page tables at 0x[0-9a-f]+ allow UserAccess \{ writable: true, executable: false \} at 0x[0-9a-f]+, whose record is None \(P3\)' ;;
        smp-unmap-4) expect_one_panic 'the page tables at 0x[0-9a-f]+ have no page at 0x[0-9a-f]+, whose record is ReadOnly \(P3\)' ;;
        smp-unmap-[56]) expect_one_panic 'the page tables at 0x[0-9a-f]+ go while a CPU uses them \(P7\)' ;;
        smp-unmap-7) expect_one_panic 'the page tables at 0x[0-9a-f]+ allow UserAccess \{ writable: false, executable: true \} at 0x[0-9a-f]+, whose record is Some\(ReadOnly\) \(P3\)' ;;
        smp-unmap-9)
            expect_status "$status_success"
            expect_lines 'KERNEL PANIC' 0
            expect_lines '^smp-unmap: migrated syscall confirmed its old CPU$' 1
            ;;
        smp-unmap-8)
            expect_status "$status_success"
            expect_lines '^Axiom: CPUs: 8 entries, 8 up, 0 skipped$' 1
            expect_lines '^smp-unmap: diagnostic ticks and busy console passed$' 1
            expect_lines '^smp-unmap: heap grew while the revoked page awaited confirmation$' 1
            expect_lines '^smp-unmap: local translation after migration passed$' 1
            expect_lines '^smp-unmap: reaper finished beside the writer$' 1
            expect_lines '^smp-unmap: shell wrote after the process settled$' 1
            if ! clean_log | awk '
                /^W+$/ && length($0) == 4096 { writer = NR }
                /^smp-unmap: reaper finished beside the writer$/ { reaper = NR }
                /^reboot: reset the machine$/ { help = NR }
                /^U+$/ && length($0) == 1023 {
                    if (!first_user) first_user = NR
                    users++
                }
                END { exit !(writer && reaper == writer + 1 && help > reaper && first_user > help && users == 3) }
            '; then
                fail_case 'the whole write, reaper line, shell help and user writes appeared out of order'
            fi
            if ! clean_log | awk '
                /^smp-unmap: ring entry [0-9]+$/ {
                    if ($NF != next_entry++) invalid = 1
                }
                END { exit !(next_entry == 16 && !invalid) }
            '; then
                fail_case 'the log ring did not print each complete entry in order'
            fi
            expect_lines '^Axiom: dropped 3 console lines$' 1
            expect_lines '^smp-unmap: after the full ring$' 1
            if ! clean_log | awk '/^L+[.][.][.]$/ && length($0) == 318 { found++ }
                END { exit !(found == 1) }'; then
                fail_case 'the long diagnostic was not cut at the UTF-8 boundary'
            fi
            expect_lines '^test smp-unmap: confirmations passed$' 1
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
        framebuffer-panic)
            expect_status 0
            expect_lines '^KERNEL PANIC at .+: intentional framebuffer panic$' 1
            ;;
        page-fault)
            expect_status "$status_failure"
            expect_lines '^KERNEL PANIC at .+: EXCEPTION: PAGE FAULT accessing 0xdeadbeef000, ' 1
            ;;
        double-fault)
            expect_status "$status_failure"
            expect_lines '^KERNEL PANIC at .+: EXCEPTION: DOUBLE FAULT, ' 1
            ;;
        bad-root)
            expect_status "$status_failure"
            expect_lines '^KERNEL PANIC at .+: switch_root: 0x1001 is not a page-table frame \(P7\)$' 1
            ;;
        memory)
            expect_status "$status_success"
            expect_lines '^Axiom: memory [0-9]+ KiB usable in [0-9]+ regions, ' 1
            expect_lines '^test memory: heap ok, ' 1
            expect_lines '^test memory: refused mappings ok, ' 1
            expect_lines '^test memory: device memory ok, ' 1
            expect_lines '^test memory: frames ok, [1-9][0-9]* handed out ' 1
            ;;
        heap-oom)
            expect_status "$status_failure"
            expect_lines '^KERNEL PANIC( at .+)?: memory allocation of [0-9]+ bytes failed$' 1
            ;;
        shell)
            expect_status 0
            expect_lines "$banner_pattern" 1
            local prompts
            prompts="$(clean_log | grep -a -o -F "$shell_prompt" | wc -l | tr -d ' ')"
            if ((prompts != shell_expected_prompts)); then
                fail_case "expected $shell_expected_prompts prompts, found $prompts"
            fi
            expect_lines '^Axiom: services: wcd started$' 1
            expect_lines '^help  echo  clear  mem  uptime  objects  usermode  devices  sector  reboot$' 1
            expect_lines '^hello$' 1
            expect_lines '^fixed$' 1
            expect_lines '^deleted$' 1
            expect_lines '^error: line too long \(max 128 characters\)$' 1
            expect_lines '^after$' 1
            expect_lines '^crlf$' 1
            expect_lines "^unknown command: frobnicate \\(try 'help'\\)$" 1
            expect_lines '^memory: [0-9]+ KiB usable in [0-9]+ regions, ' 1
            expect_lines '^uptime: [0-9]+ ticks \([0-9]+\.[0-9]{3} s\)$' 1
            expect_lines '^objects: 6/256 handles in use \(console 1, task 1, memory 1, channel 1, process 1, thread 0, address space 0, file 0, directory 1, net device 0\); 14 objects live$' 1
            expect_lines '^usage: usermode <program> \[arguments\]$' 1
            expect_lines '^usermode: no program named nosuch in /bin$' 1
            expect_lines '^pci [0-9a-f]{2}:[0-9a-f]{2}\.[0-7] [0-9a-f]{4}:[0-9a-f]{4} class [0-9a-f]{2}\.[0-9a-f]{2}$' 7
            expect_lines '^pci [0-9a-f:.]+ 1af4:1042 class 01\.00$' 1
            expect_lines '^block: virtio-blk at .*, 2048 sectors, id "axiom-data", writable, flush, queue 64, [0-9]+ requests$' 1
            expect_lines '^device memory: [1-9][0-9]* MMIO pages mapped, 10 DMA pages$' 1
            expect_lines '^sector 1: 01 00 00 00 00 00 00 00 49 eb 14 b6 d0 71 93 3d \.\.\.$' 1
            expect_lines '^sector: Driver\(OutOfRange\)$' 1
            expect_lines '^usage: sector <number>$' 1
            expect_lines '^usermode: started$' 1
            expect_lines '^(axiom> )?hello from user mode$' 1
            expect_lines '^usermode: exited with 42$' 1
            expect_lines "$(printf '\033')\\[2J$(printf '\033')\\[H" 1
            expect_lines '^rebooting$' 1
            ;;
        disk)
            expect_status 0
            expect_lines '^Axiom: /disk: FAT32, [0-9]+ clusters of 512 bytes, read-only \(device\)$' 1
            # `ls`, `cat`, and `stat` on known files from the data image.
            expect_next '^axiom\$ ls /disk$' 'hello.txt' 'README.TXT' 'empty.txt' 'big.bin' \
                'fragmented.bin' 'between.bin' 'A-NAME~1.TXT' 'notes/' 'docs/' 'bin/'
            expect_next '^axiom\$ cat /disk/hello.txt$' 'hello from the data disk'
            expect_next '^axiom\$ stat /disk/big.bin$' '/disk/big.bin: file, 100000 bytes'
            expect_next '^axiom\$ ls /disk/notes$' 'todo.txt'
            expect_next '^axiom\$ cat /disk/notes/todo.txt$' 'read the FAT'
            expect_next '^axiom\$ cat /disk/DOCS/Deep/PATH.TXT$' 'deep'
            expect_next '^axiom\$ stat /disk$' '/disk: directory, 10 entries'
            expect_next '^axiom\$ cat /disk/missing.txt$' 'cat: /disk/missing.txt: NotFound' 'sh: cat exited with 1'
            expect_next '^axiom\$ write /disk/new.txt hi$' 'write: /disk/new.txt: Unsupported' 'sh: write exited with 1'
            expect_next '^axiom\$ mkdir /disk/new$' 'mkdir: /disk/new: Unsupported' 'sh: mkdir exited with 1'
            expect_next '^axiom\$ ls$' 'bin/' 'disk/'
            expect_lines '^usermode: exited with 0$' 1
            expect_lines 'KERNEL PANIC' 0
            # The host sees the same content, through an independent reader.
            local host
            host="$(cargo run -q -p mkfatdisk -- --list target/test-fat-disk.img 2>&1 || true)"
            local expected_line
            for expected_line in \
                '/hello.txt 25 ' '/big.bin 100000 ' '/notes/todo.txt 13 ' '/docs/deep/path.txt 5 ' \
                '/a-name-that-is-longer-than-sixty-four-bytes-and-so-cannot-be-shown.txt 5 ' '/bin/hello '; do
                if ! grep -q -F -- "$expected_line" <<<"$host"; then
                    fail_case "the host listing lacks '$expected_line'"
                fi
            done
            ;;
        userland)
            expect_status 0
            # The user shell's transcript.
            expect_lines '^axiom\$ mkdir /notes$' 2
            expect_lines '^axiom\$ write /notes/hello.txt hello$' 1
            expect_next '^axiom\$ cat /notes/hello.txt$' 'hello'
            expect_lines '^hello$' 2
            expect_next '^axiom\$ ls /notes$' 'hello.txt'
            expect_next '^axiom\$ ls$' 'bin/' 'disk/' 'notes/'
            expect_lines '^/notes/hello.txt: file, 6 bytes$' 1
            # Distinct programs, an unknown one, a crash, and failures.
            expect_lines '^hello from user mode$' 1
            expect_lines '^sh: hello exited with 42$' 1
            # The pinned clock, a few seconds after boot.
            expect_lines '^axiom\$ date$' 1
            expect_lines '^2024-02-29 12:0[0-4]:[0-5][0-9] UTC$' 1
            expect_next '^axiom\$ date now$' 'usage: date' 'sh: date exited with 2'
            expect_lines '^crash: writing to an unmapped address$' 1
            expect_lines '^sh: crash terminated by page fault \(vector 14\)$' 1
            expect_lines "^unknown command: frobnicate \\(try 'help'\\)$" 1
            expect_lines '^cat: /notes/missing.txt: NotFound$' 1
            expect_lines '^sh: cat exited with 1$' 1
            expect_lines '^mkdir: /notes: AlreadyExists$' 1
            expect_lines '^sh: mkdir exited with 1$' 1
            # Back in the kernel shell after each `exit`, with nothing
            # leaked: the same objects line, and the same frames in use.
            expect_lines '^(axiom> )?Axiom user shell$' 2
            expect_lines '^usermode: exited with 0$' 2
            expect_lines '^objects: 6/256 handles in use \(console 1, task 1, memory 1, channel 1, process 1, thread 0, address space 0, file 0, directory 1, net device 0\); 14 objects live$' 2
            local frames
            # Spare stacks stay mapped for the next thread, so they are not a leak.
            frames="$(clean_log | sed -n -E 's#^memory: .* ([0-9]+)/[0-9]+ frames in use .*, ([0-9]+) spare stack frames$#\1 \2#p' | awk '{ print $1 - $2 }' | sort -u | wc -l | tr -d ' ' || true)"
            if ((frames != 1)); then
                fail_case "frames in use differ between the two mem reports"
            fi
            # Only the boot service's address space.
            expect_lines '^memory: .* [1-9][0-9]* user pages in 1 address spaces, ' 2
            expect_lines 'KERNEL PANIC' 0
            expect_lines '^rebooting$' 1
            ;;
        user)
            expect_status "$status_success"
            expect_lines '^hello from ring 3$' 2
            expect_lines '^test user: hello exited with 7$' 1
            expect_lines '^test user: ok, [1-9][0-9]* timer ticks taken in ring 3, kernel responsive after 3 user programs ' 1
            ;;
        user-negative)
            expect_status "$status_success"
            expect_lines '^user-negative: .* ok$' 24
            expect_lines '^user-negative: delegated console value equals the kernel.s console value: true$' 1
            expect_lines '^test user-negative: 24 checks passed$' 1
            ;;
        process)
            expect_status "$status_success"
            expect_lines '^process: 50 cycles \(clean exit, fault, rejected image\) left counts at baseline: ' 1
            expect_lines '^process: kernel half identical in both address spaces; user frames separate; kernel table has no user pages$' 1
            expect_lines '^process: wait returns the exit status; stale process and thread handles and ids fail$' 1
            expect_lines '^process: spawn refuses rights the parent.s handle does not hold$' 1
            expect_lines '^test process: ok, 50 spawn/wait/destroy cycles with no leaks$' 1
            ;;
        handles)
            expect_status "$status_success"
            expect_lines '^handles: .* ok$' 7
            expect_lines '^test handles: 7 checks passed$' 1
            ;;
        sched)
            expect_status "$status_success"
            expect_lines '^hello from ring 3$' 1
            expect_lines '^hello from user mode$' 1
            expect_lines '^sched: kernel task polled [1-9][0-9]* times in 10 ticks while a spinner was charged [1-9][0-9]*$' 1
            expect_lines '^sched: a spinner does not freeze the kernel; killing it releases everything$' 1
            expect_lines '^sched: two spinners charged [1-9][0-9]* and [1-9][0-9]* ticks, each progressed while the other was runnable, both finished$' 1
            expect_lines '^sched: sleeper switched in [1-3] times over [0-9]+ ticks beside a spinner$' 1
            expect_lines '^sched: killing a blocked thread releases everything$' 1
            expect_lines '^sched: a console reader keeps the input between reads, until it ends$' 1
            expect_lines '^sched: read rejects bad handles, rights, and buffers before blocking$' 1
            expect_lines '^sched: SSE and x87 programs finish; AVX, xgetbv, and rdfsbase raise a contained #UD$' 1
            expect_lines '^test sched: ok, counts at baseline after every step$' 1
            ;;
        fpu-preempt | fpu-preempt-2)
            expect_status "$status_success"
            expect_lines '^fpu-preempt: .* ok$' 10
            expect_lines '^test fpu-preempt: 10 checks passed$' 1
            ;;
        input)
            expect_status 0
            expect_lines '^input: reader blocked, 0 switch-ins over [0-9]+ ticks$' 1
            expect_lines '^(axiom> )?got: xyz$' 1
            expect_lines '^test input: reader received 4 bytes after [1-4] wake-ups; the shell left the input alone$' 1
            expect_lines 'unknown command' 0
            expect_lines '^shell$' 1
            expect_lines '^rebooting$' 1
            ;;
        fs)
            expect_status "$status_success"
            expect_lines '^fs: ' 8
            expect_lines '^test fs: ok, tree consistent and counts at baseline$' 1
            ;;
        fs-negative)
            expect_status "$status_success"
            expect_lines '^fs-negative: .* ok$' 75
            expect_lines '^test fs-negative: 75 checks passed$' 1
            ;;
        fat)
            expect_status "$status_success"
            expect_lines '^(axiom[$>] )*fat: .* ok$' 44
            expect_lines '^fat: sequential reads made at most [0-9] block requests per syscall$' 1
            expect_lines '^test fat: 44 checks passed$' 1
            expect_lines '^Axiom: /disk: FAT32, [0-9]+ clusters of 512 bytes, read-only \(device\)$' 1
            ;;
        fat-write)
            expect_status "$status_success"
            expect_lines '^Axiom: /disk: FAT32, [0-9]+ clusters of 512 bytes, read-write$' 1
            expect_lines '^(axiom[$>] )*fat-write: .* ok$' 86
            expect_lines '^test fat-write: 86 checks passed$' 1
            # The one close whose sync met the degraded volume.
            expect_lines '^objects: sync on close failed: Io$' 1
            expect_lines 'KERNEL PANIC' 0
            # Ended without a sync: consistent, but not cleanly unmounted.
            host_check unclean
            host_lists '/hello.txt 25' '/notes/todo.txt 3013' '/notes/hello.txt 6' \
                '/notes/MixedCase.md 8' '/notes/UPPER.TXT 5' '/big.bin 3000'
            ;;
        fat-write-2)
            expect_status 0
            expect_lines '^Axiom: /disk: FAT32, [0-9]+ clusters of 512 bytes, read-only \(not cleanly unmounted\)$' 1
            expect_next '^axiom\$ cat /disk/notes/hello.txt$' 'Jello'
            expect_next '^axiom\$ ls /disk/notes$' 'todo.txt' 'hello.txt' 'MixedCase.md' 'UPPER.TXT'
            expect_next '^axiom\$ write /disk/notes/new.txt hi$' \
                'write: /disk/notes/new.txt: Unsupported' 'sh: write exited with 1'
            # Nothing to sync on a read-only volume.
            expect_next '^axiom\$ sync$' 'axiom$ exit'
            expect_lines 'KERNEL PANIC' 0
            host_check unclean
            ;;
        persist)
            expect_status 0
            expect_lines '^Axiom: /disk: FAT32, [0-9]+ clusters of 512 bytes, read-write$' 1
            expect_next '^axiom\$ cat /disk/notes/hello.txt$' 'hello'
            expect_next '^axiom\$ ls /disk/notes$' 'todo.txt' 'hello.txt' 'MixedCase.md'
            expect_next '^axiom\$ rm /disk/README.TXT$' 'axiom$ mkdir /disk/made'
            expect_next '^axiom\$ rmdir /disk/made$' 'axiom$ rmdir /disk/notes'
            expect_next '^axiom\$ rmdir /disk/notes$' 'rmdir: /disk/notes: NotEmpty' 'sh: rmdir exited with 1'
            expect_next '^axiom\$ rm /disk/missing.txt$' 'rm: /disk/missing.txt: NotFound' 'sh: rm exited with 1'
            expect_next '^axiom\$ sync$' 'axiom$ exit'
            expect_lines '^rebooting$' 1
            expect_lines 'KERNEL PANIC' 0
            # The host sees the exact names and case, and a clean volume.
            host_lists '/notes/hello.txt 6' '/notes/MixedCase.md 11' '/hello.txt 25' '/notes/todo.txt 13'
            if cargo run -q -p mkfatdisk -- --list "target/test-disk-$case.img" | grep -q -i '^/readme\.txt '; then
                fail_case "the host still lists the removed README.TXT"
            fi
            host_check clean
            ;;
        edit)
            expect_status "$status_success"
            expect_lines '^(axiom[$>] )*edit: .* ok$' 29
            expect_lines '^test edit: 29 checks passed$' 1
            expect_lines '^objects: sync on close failed: Io$' 1
            expect_lines 'KERNEL PANIC' 0
            # What the editor told the user, each failure in its own words.
            expect_seen 'saved 11 bytes to disk/notes/new.txt' \
                'unsaved changes: Ctrl-Q again discards them' \
                'edit: disk/big.bin: too large (100000 bytes; the limit is 65536)' \
                'edit: disk/notes: is a directory' \
                'buffer full (65536 bytes): nothing inserted' \
                'save failed: no space left on the disk; disk/notes/todo.txt is unchanged' \
                'save failed: I/O error, disk now read-only; disk/notes/new.txt is unchanged' \
                'save failed: the disk is read-only; disk/notes/new.txt is unchanged'
            # The host's reader agrees, and the volume is consistent (left
            # unclean by the injected failure).
            host_lists '/notes/todo.txt 24' '/notes/new.txt 14' '/notes/copy.md 13' \
                '/hello.txt 25' '/big.bin 100000'
            host_check unclean
            ;;
        ipc)
            expect_status "$status_success"
            expect_lines '^(axiom[$>] )*ipc: .* ok$' 49
            expect_lines '^test ipc: 49 checks passed$' 1
            expect_lines 'KERNEL PANIC' 0
            ;;
        abi-version)
            expect_status "$status_success"
            expect_lines '^(axiom[$>] )*abi-version: .* ok$' 23
            expect_lines '^test abi-version: 23 checks passed$' 1
            expect_lines '^Axiom: program refused: built for kernel ABI 1\.27, this kernel has 1\.26$' 1
            expect_lines '^Axiom: program refused: built for kernel ABI [0-9.]+, this kernel has 1\.26$' 4
            expect_lines '^hello from user mode$' 5
            expect_lines 'KERNEL PANIC' 0
            ;;
        tickets)
            expect_status "$status_success"
            expect_lines '^tickets: .* ok$' 11
            expect_lines '^test tickets: 11 checks passed$' 1
            expect_lines 'KERNEL PANIC' 0
            ;;
        linux-probe | linux-applets | linux-startup | linux-io)
            local count
            case "$case" in
                linux-probe) count=35 ;;
                linux-applets) count=4 ;;
                linux-startup) count=2 ;;
                linux-io) count=4 ;;
            esac
            expect_status "$status_success"
            expect_lines "^$case: .* ok$" "$count"
            expect_lines "^test $case: $count checks passed$" 1
            expect_lines 'KERNEL PANIC' 0
            if [[ "$case" == linux-startup ]] && ! awk '
                $1 == "linux-startup" && $2 == "placement" && $4 ~ /^[0-9]+\r?$/ {
                    if ($3 == "startup-low") { low = $4; low_seen++ }
                    if ($3 == "startup-high") { high = $4; high_seen++ }
                }
                END { exit !(low_seen == 1 && high_seen == 1 && high - low == 4194304) }
            ' "$log"; then
                fail_case "Linux startup writes do not show a 4 MiB PIE bias difference"
            fi
            local fixtures=tests/compatibility/linux
            if [[ "$case" == linux-io ]]; then
                local candidate="${log%.log}.frames"
                tr -d '\r' <"$log" | awk '/^LINUX_FRAME /' >"$candidate"
                if ! python3 -B "$fixtures/reference.py" compare io --axiom \
                    "$fixtures/io.expected.frames" "$candidate"; then
                    fail_case "Linux I/O frames differ from the reference"
                fi
            elif ! tr -d '\r' <"$log" | awk '/^LINUX_FRAME /' |
                cmp -s "$fixtures/${case#linux-}.expected.frames" -; then
                fail_case "Linux ${case#linux-} frames differ from the reference"
            fi
            ;;
        linux-stop)
            expect_status "$status_success"
            expect_lines '^linux-stop: .* ok$' 16
            expect_lines '^test linux-stop: 16 checks passed$' 1
            expect_lines 'KERNEL PANIC' 0
            ;;
        linux-batch)
            local guests=1 counting=0
            if [[ "$session" == linux-batch-2 || "$session" == linux-batch-4 ]]; then guests=4; fi
            if [[ "$session" == linux-batch-3 || "$session" == linux-batch-4 ]]; then counting=1; fi
            expect_status "$status_success"
            expect_lines '^test linux-batch: 1 checks passed$' 1
            expect_lines '^linux-batch-timing batches=20 size=256 .*unit=virtual-tsc-tick$' "$guests"
            expect_lines "^linux-batch-count guests=$guests getuid=$((guests * 5120)) .*messages=0 " "$counting"
            expect_lines 'KERNEL PANIC' 0
            ;;
        tickets-stop | tickets-stop-smp)
            local count=3
            if ((qemu_cpus >= 4)); then
                count=11
            fi
            expect_status "$status_success"
            expect_lines '^tickets-stop: .* ok$' "$count"
            expect_lines "^test tickets-stop: $count checks passed$" 1
            expect_lines 'KERNEL PANIC' 0
            ;;
        tickets-negative)
            expect_status "$status_success"
            expect_lines '^tickets-negative: .* ok$' 13
            expect_lines '^test tickets-negative: 13 checks passed$' 1
            expect_lines 'KERNEL PANIC' 0
            ;;
        user-copy)
            expect_status "$status_success"
            expect_lines '^(axiom[$>] )*user-copy: .* ok$' 187
            expect_lines '^test user-copy: 187 checks passed$' 1
            expect_lines 'user-copy: this line appears once' 1
            expect_lines 'KERNEL PANIC' 0
            expect_peer_lines 'quit' 1
            expect_clean_peer
            ;;
        mem-objects)
            expect_status "$status_success"
            expect_lines '^mem-objects: .* ok$' 121
            expect_lines '^test mem-objects: 121 checks passed$' 1
            expect_lines 'KERNEL PANIC' 0
            ;;
        mem-negative)
            expect_status "$status_success"
            expect_lines '^mem-negative: .* ok$' 209
            expect_lines '^test mem-negative: 209 checks passed$' 1
            expect_lines 'KERNEL PANIC' 0
            ;;
        mem-program)
            expect_status "$status_success"
            expect_lines '^mem-program: .* ok$' 22
            expect_lines '^test mem-program: 22 checks passed$' 1
            expect_lines 'memory allocation of 1099511627776 bytes failed' 1
            expect_lines 'KERNEL PANIC' 0
            ;;
        shm)
            expect_status "$status_success"
            expect_lines '^shm: .* ok$' 34
            expect_lines '^test shm: 34 checks passed$' 1
            expect_lines 'KERNEL PANIC' 0
            ;;
        shm-negative)
            expect_status "$status_success"
            expect_lines '^shm-negative: .* ok$' 52
            expect_lines '^test shm-negative: 52 checks passed$' 1
            expect_lines 'KERNEL PANIC' 0
            ;;
        msg-call)
            expect_status "$status_success"
            expect_lines '^msg-call: .* ok$' 171
            expect_lines '^test msg-call: 171 checks passed$' 1
            expect_lines '^msg-call: quota_three_payer_call_atomic ok$' 1
            expect_lines '^msg-call: quota_late_reply_refunds ok$' 1
            expect_lines 'KERNEL PANIC' 0
            ;;
        msg|msg-negative)
            local message_checks=104
            if [[ "$session" == msg-negative ]]; then
                message_checks=134
            else
                expect_lines '^msg: quota_empty_and_legacy_prepaid ok$' 1
                expect_lines '^msg: quota_receive_leaves_front ok$' 1
            fi
            expect_status "$status_success"
            expect_lines "^$session: .* ok$" "$message_checks"
            expect_lines "^test $session: $message_checks checks passed$" 1
            expect_lines 'KERNEL PANIC' 0
            ;;
        jobs-root)
            expect_status "$status_success"
            expect_lines '^jobs-root: .* ok$' 20
            expect_lines '^test jobs-root: 20 checks passed$' 1
            expect_lines 'KERNEL PANIC' 0
            ;;
        stop | last-close | delegate-end | delegate-negative | delegate-spawn | delegate-smp | limits | fault-wait | threads | threads-negative | thread-program | tls | futex | waitset | timers)
            local stop_checks=0
            case "$session" in
                stop) stop_checks=138 ;;
                last-close) stop_checks=22 ;;
                delegate-end) stop_checks=197 ;;
                delegate-negative) stop_checks=160 ;;
                delegate-spawn) stop_checks=16 ;;
                delegate-smp) stop_checks=7 ;;
                limits) stop_checks=51 ;;
                fault-wait) stop_checks=31 ;;
                threads) stop_checks=164 ;;
                threads-negative) stop_checks=61 ;;
                thread-program) stop_checks=21 ;;
                tls) stop_checks=17 ;;
                futex) stop_checks=302 ;;
                waitset) stop_checks=211 ;;
                timers) stop_checks=92 ;;
            esac
            expect_status "$status_success"
            expect_lines "^(axiom[\$>] )*$session: .* ok\$" "$stop_checks"
            expect_lines "^test $session: $stop_checks checks passed\$" 1
            expect_lines 'KERNEL PANIC' 0
            if [[ "$session" == delegate-negative ]]; then
                expect_lines '^Axiom: fault in process [0-9]+ "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA", thread [0-9]+ "child-entry" at .*: MemoryAccess$' 1
            fi
            if [[ "$session" == limits ]]; then
                expect_lines '^limits: heap_partial_growth_rollback and heap_growth_keeps_emergency_reserve passed$' 1
                expect_lines '^limits: heap cap, saturated process exit, and reuse passed$' 1
                expect_lines '^limits: user range preparation grew the heap$' 1
                expect_lines '^limits: RAMFS mutations grew the heap$' 1
                if ((qemu_cpus >= 4)); then
                    expect_lines '^limits: four CPUs grew the heap together$' 1
                fi
            fi
            if [[ "$session" == stop || "$session" == waitset ]]; then
                expect_peer_lines 'quit' 1
                expect_clean_peer
            fi
            ;;
        futex-2 | timers-2 | udev-set-2)
            local wait_case="${session%-2}" wait_checks
            case "$session" in
                futex-2) wait_checks=17 ;;
                timers-2) wait_checks=6 ;;
                udev-set-2)
                    wait_checks=3
                    expect_lines '^devicetest: ' 0
                    ;;
            esac
            expect_status "$status_success"
            expect_lines '^Axiom: CPUs: 4 entries, 4 up, 0 skipped$' 1
            expect_lines "^$wait_case: .* ok$" "$wait_checks"
            expect_lines "^test $wait_case: $wait_checks checks passed$" 1
            expect_lines 'KERNEL PANIC' 0
            ;;
        net)
            expect_status "$status_success"
            expect_lines '^Axiom: net: virtio-net at [0-9a-f]{2}:[0-9a-f]{2}\.[0-7], mac 52:54:00:12:34:56, 0 sent, 0 received, 0 dropped, 0 malformed$' 1
            expect_lines '^(axiom[$>] )*net: .* ok$' 28
            expect_lines '^test net: 28 checks passed$' 1
            expect_lines 'KERNEL PANIC' 0
            # The peer's side: echoes, the 40-frame burst, and the quit.
            expect_peer_lines 'burst 19 -> 40 frames' 1
            expect_peer_lines 'quit' 1
            expect_clean_peer
            ;;
        netd)
            expect_status "$status_success"
            expect_lines '^Axiom: net: virtio-net at [0-9a-f]{2}:[0-9a-f]{2}\.[0-7], mac 52:54:00:12:34:56, ' 1
            expect_lines '^(axiom[$>] )*netd: .* ok$' 65
            expect_lines '^test netd: 65 checks passed$' 1
            expect_lines 'KERNEL PANIC' 0
            # The peer's side: what it answered, what it saw, and nothing
            # malformed or unexpected from the guest.
            expect_peer_lines 'arp request for 10.0.2.2 from 10.0.2.15: replied' 1
            expect_peer_lines 'arp request for 10.0.2.3 from 10.0.2.15: no answer' 3
            expect_peer_lines 'arp request for 10.0.2.4 from 10.0.2.15: no answer' 3
            expect_peer_lines 'arp request for 10.0.2.5 from 10.0.2.15: no answer' 3
            expect_peer_lines 'malformed: 14 frames' 1
            expect_peer_lines 'ping-me: arp request and echo request sent' 1
            expect_peer_lines 'arp reply: 10.0.2.15 is at 52:54:00:12:34:56' 1
            expect_peer_lines 'icmp echo reply from 10.0.2.15 seq 1 len 13: ok' 1
            expect_peer_lines 'icmp echo request seq 8 len 12: silent' 1
            expect_peer_lines 'tcp reset: sent rst' 2
            expect_peer_lines 'quit' 1
            expect_clean_peer
            ;;
        ping)
            expect_status 0
            expect_lines '^Axiom: services: wcd started$' 1
            expect_lines '^Axiom: services: netd started$' 1
            expect_next '^axiom\$ ping 10\.0\.2\.2$' 'PING 10.0.2.2: 32 data bytes'
            expect_lines '^32 bytes from 10\.0\.2\.2: seq [123], ttl 64, time [0-9]+ ms$' 3
            expect_lines '^--- 10\.0\.2\.2: 3 sent, 3 received$' 1
            expect_next '^axiom\$ ping 10\.0\.2\.3 1$' 'PING 10.0.2.3: 32 data bytes' \
                '10.0.2.3: seq 1: unreachable (no ARP reply)' '--- 10.0.2.3: 1 sent, 0 received' \
                'sh: ping exited with 1'
            expect_next '^axiom\$ ping 192\.0\.2\.80 1$' 'PING 192.0.2.80: 32 data bytes'
            expect_lines '^32 bytes from 192\.0\.2\.80: seq 1, ttl 64, time [0-9]+ ms$' 1
            expect_lines '^--- 192\.0\.2\.80: 1 sent, 1 received$' 1
            expect_next '^axiom\$ ping 10\.0\.2\.255$' 'PING 10.0.2.255: 32 data bytes' \
                'ping: 10.0.2.255: no route' 'sh: ping exited with 1'
            expect_next '^axiom\$ ping nowhere$' 'usage: ping <address> [count]' 'sh: ping exited with 2'
            expect_next '^axiom\$ ping 10\.0\.2\.2 11$' 'usage: ping <address> [count]' 'sh: ping exited with 2'
            expect_lines '^axiom\$ net$' 1
            expect_lines '^address 10\.0\.2\.15/24 \(DHCP Bound, lease 3600 s, [0-9]+ s left\)$' 1
            expect_lines '^router 10\.0\.2\.2, DNS 10\.0\.2\.2, DHCP server 10\.0\.2\.2$' 1
            expect_lines '^device 52:54:00:12:34:56 \(ok\): [0-9]+ frames in, [0-9]+ out, 0 send failures$' 1
            expect_lines "^identifiers: from the kernel's entropy source$" 1
            expect_lines '^dhcp: 1 discovers, 1 offers, 1 requests, 1 acks, 0 naks, 0 ignored, 0 renewals$' 1
            expect_lines '^arp 10\.0\.2\.2 at 02:00:00:00:00:01$' 1
            expect_lines '^peer\.axiom\.test has address 10\.0\.2\.2 \(ttl 60 s\)$' 1
            expect_lines '^peer\.axiom\.test has address 10\.0\.2\.2 \(cached, ttl [0-9]+ s\)$' 1
            expect_next '^axiom\$ host nope\.axiom\.test$' 'host: nope.axiom.test: not found' 'sh: host exited with 1'
            expect_next '^axiom\$ host bad\.\.name$' 'host: bad..name: not a valid name' 'sh: host exited with 1'
            expect_next '^axiom\$ nc peer\.axiom\.test 7 hello over tcp$' 'hello over tcp'
            expect_next '^axiom\$ nc 10\.0\.2\.2 9999$' 'nc: 10.0.2.2 9999: connection refused' 'sh: nc exited with 1'
            expect_next '^axiom\$ fetch http://peer\.axiom\.test/small\.txt$' 'hello from netpeer'
            expect_next '^axiom\$ fetch https://peer\.axiom\.test/small\.txt$' 'hello from netpeer'
            expect_next '^axiom\$ fetch http://far\.axiom\.test/small\.txt$' 'hello from netpeer'
            expect_lines '^tcp: 0 opened, 0 established, 0 refused, 0 reset, 0 timed out, 0 aborted, 0 retransmissions, 0 invalid$' 1
            # Nothing outlives the session but the two boot services.
            expect_lines '^objects: 9/256 handles in use \(console 1, task 1, memory 1, channel 2, process 2, thread 0, address space 0, file 0, directory 1, net device 1\); 25 objects live$' 2
            expect_lines 'KERNEL PANIC' 0
            expect_peer_lines 'arp request for 10.0.2.2 from 10.0.2.15: replied' 1
            expect_peer_lines 'arp request for 10.0.2.3 from 10.0.2.15: no answer' 3
            expect_peer_lines 'icmp echo request seq [123] len 32: replied' 3
            expect_peer_lines 'icmp echo request to 192.0.2.80 seq 1 len 32: replied' 1
            expect_peer_lines 'dns query far.axiom.test -> 192.0.2.80' 1
            expect_peer_lines 'http GET /small.txt to 192.0.2.80 -> 200 \(77 bytes\)' 1
            expect_peer_lines 'dhcp discover -> offer 10.0.2.15' 1
            expect_peer_lines 'dhcp request 10.0.2.15 \(selecting\) -> ack' 1
            expect_peer_lines 'dns query peer.axiom.test -> 10.0.2.2' 1
            expect_peer_lines 'dns query nope.axiom.test -> nxdomain' 1
            expect_peer_lines 'tcp closed \(port 7, 15 bytes in, 15 out\)' 1
            expect_peer_lines 'tcp syn to 9999: refused' 1
            expect_peer_lines 'http GET /small.txt -> 200 \(77 bytes\)' 1
            expect_peer_lines 'https GET /small.txt on 443 -> 200 \(77 bytes\)' 1
            expect_clean_peer
            ;;
        http)
            expect_status "$status_success"
            expect_lines '^(axiom[$>] )*http: .* ok$' 13
            expect_lines '^test http: 13 checks passed$' 1
            expect_lines 'KERNEL PANIC' 0
            # What `fetch` printed.
            expect_lines '^hello from netpeer$' 1
            expect_lines '^fetch: saved 20000 bytes to disk/http/big\.bin$' 1
            expect_lines '^fetch: saved 24 bytes to disk/http/chunked\.txt$' 1
            expect_lines '^no length: until the close$' 1
            expect_lines '^fetch: saved 27 bytes to disk/http/small\.txt$' 1
            expect_lines '^fetch: saved 19 bytes to disk/http/small\.txt$' 1
            expect_lines '^fetch: http://peer\.axiom\.test/missing: 404 Not Found$' 1
            expect_lines '^fetch: http://peer\.axiom\.test/redirect: 301 Moved Permanently; redirect to http://peer\.axiom\.test/small\.txt not followed$' 1
            expect_lines '^fetch: http://peer\.axiom\.test/huge-header: response header too large$' 1
            expect_lines '^fetch: http://peer\.axiom\.test/many-headers: too many header lines$' 1
            expect_lines '^fetch: http://peer\.axiom\.test/(conflict|te-and-length): conflicting body lengths$' 2
            expect_lines '^fetch: http://peer\.axiom\.test/bad-chunk: invalid chunked framing$' 1
            expect_lines '^fetch: http://peer\.axiom\.test/short: connection closed before the end of the body$' 1
            expect_lines '^fetch: http://peer\.axiom\.test/silent: timed out$' 1
            expect_lines '^fetch: ftp://peer\.axiom\.test/: only http:// and https:// URLs are supported$' 1
            expect_lines '^fetch: http://peer\.axiom\.test:99999/: not a valid URL$' 1
            expect_lines '^fetch: http://nope\.axiom\.test/: host not found$' 1
            expect_lines '^usage: fetch <url> \[file\]$' 1
            # The peer's side: every request exactly as `fetch` sends it.
            expect_peer_lines 'http GET /small.txt -> 200 \(77 bytes\)' 2
            expect_peer_lines 'http GET /big.bin -> 200 \(20061 bytes\)' 1
            expect_peer_lines 'http GET /chunked.txt -> 200 .*' 1
            expect_peer_lines 'http GET /close.txt -> 200 .*' 2
            expect_peer_lines 'http GET /missing -> 404 .*' 1
            expect_peer_lines 'http GET /redirect -> 301 .*' 1
            expect_peer_lines 'http GET /(huge-header|many-headers|bad-chunk|conflict|te-and-length|short) -> 200 .*' 6
            expect_peer_lines 'http GET /silent -> no answer' 1
            expect_peer_lines 'dns query nope.axiom.test -> nxdomain' 1
            expect_clean_peer
            # The saved files, read on the host; the saves were synced.
            host_lists '/http/big.bin 20000' '/http/chunked.txt 24' '/http/small.txt 19'
            host_check clean
            ;;
        https | https-2)
            expect_status "$status_success"
            expect_lines 'KERNEL PANIC' 0
            if [[ "$session" == https ]]; then
                expect_lines '^(axiom[$>] )*https: .* ok$' 14
                expect_lines '^test https: 14 checks passed \(RDRAND\)$' 1
                expect_lines '^hello from netpeer$' 6
                expect_lines '^fetch: saved 20000 bytes to disk/https/big\.bin$' 1
                expect_lines '^fetch: saved 20000 bytes to disk/https/rsa\.bin$' 1
                expect_lines '^fetch: saved 19 bytes to disk/https/small\.txt$' 1
                expect_lines '^no length: until the close$' 2
                # Every refusal, by reason (port 4432 twice: once saving).
                local refusal
                for refusal in '4431/small\.txt: the certificate is for another name' \
                    '4433/small\.txt: the certificate is not valid yet' \
                    "4434/small\\.txt: the certificate's issuer is not trusted" \
                    "4435/small\\.txt: the certificate's signature is invalid" \
                    '4436/small\.txt: the certificate was issued by a non-CA' \
                    '4437/small\.txt: the TLS handshake failed \(InvalidCipherSuite\)' \
                    '4439/close\.txt: the connection closed without close_notify' \
                    "4441/small\\.txt: the certificate's signature is invalid" \
                    "4443/small\\.txt: the certificate's signature is invalid" \
                    '4445/small\.txt: the server sent no certificate, or too many'; do
                    expect_lines "^fetch: https://peer\\.axiom\\.test:$refusal\$" 1
                done
                expect_lines '^fetch: https://peer\.axiom\.test:4432/small\.txt: the certificate has expired$' 2
                expect_lines '^fetch: https://peer\.axiom\.test/small\.txt: no valid clock, so no HTTPS$' 1
                expect_lines '^fetch: https://peer\.axiom\.test/small\.txt: the entropy source failed, so no HTTPS$' 1
                # The peer's side: TLS 1.3 with the one suite, each request
                # as sent, and the downgrade.
                expect_peer_lines 'tls on (443|4438|4439|4440|4442|4444): handshake done \(TLSv1_3, TLS13_AES_128_GCM_SHA256\)' 10
                expect_peer_lines 'https GET /small.txt on 443 -> 200 \(77 bytes\)' 2
                expect_peer_lines 'https GET /big.bin on 443 -> 200 \(20061 bytes\)' 1
                expect_peer_lines 'https GET /small.txt on 4438 -> 200 \(77 bytes\)' 1
                expect_peer_lines 'https GET /close.txt on (443|4439) -> 200 \(65 bytes\)' 2
                expect_peer_lines 'https GET /small.txt on 4439 -> 200 \(77 bytes\)' 1
                expect_peer_lines 'https GET /big.bin on 4440 -> 200 \(20061 bytes\)' 1
                expect_peer_lines 'https GET /small.txt on (4442|4444) -> 200 \(77 bytes\)' 2
                expect_peer_lines 'tls downgrade: sent a TLS 1.2 ServerHello' 1
                expect_peer_lines 'http GET /small.txt -> 200 \(77 bytes\)' 1
                host_lists '/https/big.bin 20000' '/https/rsa.bin 20000' '/https/small.txt 19' '/etc/anchors 860'
            else
                expect_lines '^(axiom[$>] )*https: .* ok$' 3
                expect_lines '^test https: 3 checks passed \(no RDRAND\)$' 1
                expect_lines '^fetch: https://peer\.axiom\.test/small\.txt: no entropy source, so no HTTPS$' 1
                expect_peer_lines 'tls on .*' 0
                expect_peer_lines 'http GET /small.txt -> 200 \(77 bytes\)' 1
            fi
            expect_clean_peer
            host_check clean
            ;;
        clock | clock-2)
            expect_status "$status_success"
            expect_lines '^Axiom: clock: 2024-02-29 12:0[0-4]:[0-5][0-9] UTC \(CMOS\)$' 1
            expect_lines '^clock: time\(\) minus a fresh CMOS reading: Ok\(-?[0-2]\) s$' 1
            expect_lines 'KERNEL PANIC' 0
            if [[ "$session" == clock ]]; then
                expect_lines '^Axiom: entropy: RDRAND$' 1
                expect_lines '^(axiom[$>] )*clock: .* ok$' 23
                expect_lines '^test clock: 23 checks passed \(RDRAND\)$' 1
            else
                expect_lines '^Axiom: entropy: none \(no RDRAND\)$' 1
                expect_lines '^(axiom[$>] )*clock: .* ok$' 19
                expect_lines '^test clock: 19 checks passed \(no RDRAND\)$' 1
            fi
            expect_peer_lines 'dhcp discover -> offer 10.0.2.15' 1
            expect_clean_peer
            ;;
        tcp)
            expect_status "$status_success"
            expect_lines '^(axiom[$>] )*tcp: .* ok$' 40
            expect_lines '^test tcp: 40 checks passed$' 1
            expect_lines 'KERNEL PANIC' 0
            # The peer's side of every connection.
            expect_peer_lines 'tcp syn to 7 from [0-9]+ -> syn-ack \(guest mss 1460\)' 9
            expect_peer_lines 'tcp closed \(port 7, 3000 bytes in, 3000 out\)' 1
            expect_peer_lines 'tcp lossy: dropped seq 0 len 21' 1
            expect_peer_lines 'tcp lossy: retransmission seq 0 len 21' 1
            expect_peer_seen 'tcp window 0 from guest'
            expect_peer_seen 'tcp window open from guest'
            expect_peer_lines 'tcp bulk: 10000 bytes sent' 2
            expect_peer_lines 'tcp closed \(port 19, 0 bytes in, 10000 out\)' 2
            expect_peer_lines 'tcp syn to 9999: refused' 1
            expect_peer_lines 'tcp syn to 2002: ignored' 3
            expect_peer_lines 'tcp reset: sent rst' 1
            expect_peer_lines 'tcp invalid: sent 4 invalid segments' 1
            expect_peer_lines 'tcp closed \(port 2003, 2 bytes in, 3 out\)' 1
            expect_peer_lines 'tcp rst from guest \(port 7\)' 8
            expect_peer_lines 'tcp syn to 2004 from .*' 4
            expect_clean_peer
            ;;
        dns)
            expect_status "$status_success"
            expect_lines '^(axiom[$>] )*dns: .* ok$' 22
            expect_lines '^test dns: 22 checks passed$' 1
            expect_lines 'KERNEL PANIC' 0
            expect_peer_lines 'dhcp discover -> offer 10.0.2.15' 1
            expect_peer_lines 'dhcp request 10.0.2.15 \(selecting\) -> ack' 1
            expect_peer_lines 'dhcp request 10.0.2.15 \(renewing\) -> ack' 1
            expect_peer_lines 'dns query peer.axiom.test -> 10.0.2.2' 1
            expect_peer_lines 'dns query alias.axiom.test -> alias of peer.axiom.test, 10.0.2.2' 1
            expect_peer_lines 'dns query mismatch.axiom.test -> another id, then 10.0.2.40' 1
            expect_peer_lines 'dns query short.axiom.test -> 10.0.2.30, ttl 1' 2
            expect_peer_lines 'dns query silent.axiom.test -> no response' 5
            expect_peer_lines 'dns query (nope|empty|servfail|truncated|cyclic)\.axiom\.test -> .*' 5
            expect_peer_lines 'dns query oversized.axiom.test -> oversized, [0-9]+ bytes' 1
            expect_peer_lines 'dns query .*' 16
            expect_clean_peer
            ;;
        route)
            expect_status "$status_success"
            expect_lines '^(axiom[$>] )*route: .* ok$' 15
            expect_lines '^test route: 15 checks passed$' 1
            expect_lines 'KERNEL PANIC' 0
            # The peer's side: the far host answered through the router;
            # ARP named the router and the silent on-link host only.
            expect_peer_lines 'dhcp request 10.0.2.15 \(selecting\) -> ack' 1
            expect_peer_lines 'arp request for 10.0.2.2 from 10.0.2.15: replied' 1
            expect_peer_lines 'arp request for 10.0.2.3 from 10.0.2.15: no answer' 3
            expect_peer_lines 'arp request for .*' 4
            expect_peer_lines 'icmp echo request to 192.0.2.80 seq 1 len 18: replied' 1
            expect_peer_lines 'dns query far.axiom.test -> 192.0.2.80 \(at 192.0.2.80\)' 1
            expect_peer_lines 'dns query peer.axiom.test -> 10.0.2.2 \(at 192.0.2.80\)' 1
            expect_peer_lines 'tcp syn to 192.0.2.80:7 from .* -> syn-ack \(guest mss 1460\)' 1
            expect_peer_lines 'tcp closed \(port 7, 2000 bytes in, 2000 out\)' 1
            expect_peer_lines 'router: nothing at 198.51.100.1, dropped' 1
            expect_peer_lines 'router: .*' 1
            expect_clean_peer
            ;;
        services)
            expect_status "$status_success"
            expect_lines '^(axiom[$>] )*services: .* ok$' 71
            expect_lines '^test services: 71 checks passed$' 1
            expect_lines '^wc: disk/notes/todo.txt: count outcome unknown$' 2
            expect_lines '^1 3 13 disk/notes/todo.txt$' 1
            expect_lines '^wc: no counting service$' 1
            expect_lines 'KERNEL PANIC' 0
            ;;
        service)
            expect_status 0
            expect_next '^axiom\$ wc /disk/notes/todo.txt$' '1 3 13 /disk/notes/todo.txt'
            expect_next '^axiom\$ wc /disk/big.bin$' '391 1955 100000 /disk/big.bin'
            expect_next '^axiom\$ wc /disk$' 'wc: /disk: IsDirectory' 'sh: wc exited with 1'
            expect_next '^axiom\$ wc /disk/nope.txt$' 'wc: /disk/nope.txt: NotFound' 'sh: wc exited with 1'
            expect_next '^axiom\$ wc$' 'usage: wc <path>' 'sh: wc exited with 2'
            # Nothing outlives the session but the boot service (its
            # process and the kernel's connect endpoint).
            expect_lines '^objects: 6/256 handles in use \(console 1, task 1, memory 1, channel 1, process 1, thread 0, address space 0, file 0, directory 1, net device 0\); 14 objects live$' 2
            expect_lines 'KERNEL PANIC' 0
            ;;
        editor)
            expect_status 0
            expect_lines '^Axiom: /disk: FAT32, [0-9]+ clusters of 512 bytes, read-write$' 1
            expect_seen 'saved 23 bytes to /disk/notes/todo.txt' 'unsaved changes'
            expect_next 'axiom\$ cat /disk/notes/todo.txt$' 'read the FAT persisted'
            expect_next 'axiom\$ ls /disk/notes$' 'todo.txt'
            expect_lines 'KERNEL PANIC' 0
            host_lists '/notes/todo.txt 23'
            host_check clean
            ;;
        editor-2)
            expect_status 0
            expect_lines '^Axiom: /disk: FAT32, [0-9]+ clusters of 512 bytes, read-write$' 1
            expect_next 'axiom\$ cat /disk/notes/todo.txt$' 'read the FAT persisted'
            expect_lines 'KERNEL PANIC' 0
            host_check clean
            ;;
        persist-2)
            expect_status 0
            expect_lines '^Axiom: /disk: FAT32, [0-9]+ clusters of 512 bytes, read-write$' 1
            expect_next '^axiom\$ cat /disk/notes/hello.txt$' 'hello'
            expect_next '^axiom\$ ls /disk/notes$' 'todo.txt' 'hello.txt' 'MixedCase.md'
            expect_next '^axiom\$ stat /disk/notes/MixedCase.md$' '/disk/notes/MixedCase.md: file, 11 bytes'
            expect_next '^axiom\$ ls /disk$' 'hello.txt' 'empty.txt' 'big.bin' \
                'fragmented.bin' 'between.bin' 'A-NAME~1.TXT' 'notes/' 'docs/' 'bin/'
            expect_lines '^rebooting$' 1
            expect_lines 'KERNEL PANIC' 0
            host_check clean
            ;;
        block)
            expect_status "$status_success"
            expect_lines '^block: .* ok$' 46
            expect_lines '^test block: 46 checks passed, [0-9]+ requests, device healthy$' 1
            expect_lines '^Axiom: block: virtio-blk at [0-9a-f]{2}:[0-9a-f]{2}\.[0-7], 2048 sectors, id "axiom-data", writable, flush, queue 64, 1 requests$' 1
            ;;
        device-reset)
            expect_status "$status_success"
            expect_lines '^device-reset: .* ok$' 37
            expect_lines '^test device-reset: 37 checks passed$' 1
            ;;
        udev-reset)
            expect_status "$status_success"
            expect_lines '^udev-reset: .* ok$' 86
            expect_lines '^test udev-reset: 86 checks passed$' 1
            expect_lines '^devices: PCI 01:00\.0 is assigned and trusted$' 27
            expect_lines '^devices: PCI 01:00\.0 is stuck and stays out of use: device kept its state through the reset$' 7
            ;;
        udev-stop)
            expect_status "$status_success"
            expect_lines '^udev-stop: .* ok$' 98
            expect_lines '^test udev-stop: 98 checks passed$' 1
            expect_lines '^devicetest: ' 0
            expect_lines '^devices: PCI 01:00\.0 is assigned and trusted$' 40
            expect_lines '^devices: PCI 01:00\.0 is stuck and stays out of use: device kept its state through the reset$' 4
            ;;
        udev-blk)
            expect_status "$status_success"
            expect_lines '^udev-blk: .* ok$' 67
            expect_lines '^test udev-blk: 67 checks passed$' 1
            expect_lines '^devicetest: ' 0
            ;;
        udev-driver)
            expect_status "$status_success"
            expect_lines '^udev-driver: .* ok$' 46
            expect_lines '^test udev-driver: 46 checks passed$' 1
            # The programs write nothing, also when they panic.
            expect_lines '^panicked' 0
            host_check clean
            host_compares_copies
            ;;
        udev-set)
            expect_status "$status_success"
            expect_lines '^udev-set: .* ok$' 112
            expect_lines '^test udev-set: 112 checks passed$' 1
            expect_lines '^devicetest: ' 0
            ;;
        udev-restart)
            # The reset ends QEMU with -no-reboot.
            expect_status 0
            expect_lines '^udev-restart: the running driver opened its I/O BAR$' 1
            expect_lines '^udev-restart: before the reset: port bitmap disabled$' 1
            expect_lines '^udev-restart: with the shell: (Running|Stuck|Kernel) disk, bus mastering on$' 3
            # Nobody stopped these two before.
            expect_lines '^udev-restart: before the reset: (Running|Stuck) disk, bus mastering off$' 2
            expect_lines '^udev-restart: before the reset: Kernel disk, bus mastering on$' 1
            ;;
        serial-input)
            expect_status "$status_success"
            expect_lines '^serial-input: delivery count and wait-set bit passed$' 1
            expect_lines '^serial-input: concurrent drain passed$' 1
            expect_lines '^serial-input: output errors followed their byte and owner$' 1
            expect_lines '^EXCEPTION: BREAKPOINT at 0x[0-9a-f]+$' 1
            expect_lines '^serial-input: refused diagnostic' 0
            expect_lines '^serial-input: diagnostic line completed$' 1
            expect_lines '^serial-input: receive pulse passed$' 1
            expect_lines '^serial-input: sleeping reader woke without a tick$' 1
            expect_lines '^test serial-input: passed$' 1
            ;;
        serial-input-2)
            expect_one_panic 'serial-input: panic while a peer holds the receiver'
            expect_lines 'did not halt' 0
            ;;
        udev-negative)
            expect_status "$status_success"
            expect_lines '^udev-negative: .* ok$' 351
            expect_lines '^test udev-negative: 351 checks passed$' 1
            # A refused call does not log an assignment.
            expect_lines '^devices: PCI .* is assigned and trusted$' 74
            ;;
        udev-negative-2)
            expect_status "$status_success"
            expect_lines 'KERNEL PANIC' 0
            expect_lines '^test udev-negative: 3 checks passed$' 1
            ;;
        spawn)
            expect_status "$status_success"
            # Shell prompts have no newline, so a check line may follow one.
            expect_lines '^(axiom[$>] )*spawn: .* ok$' 127
            expect_lines '^test spawn: 127 checks passed$' 1
            expect_lines 'hello from user mode$' 27
            expect_lines '^sh: hello exited with 42$' 11
            expect_lines '^sh: crash terminated by page fault \(vector 14\)$' 10
            expect_lines 'Axiom user shell$' 10
            # The kernel shell never saw the lines meant for its child.
            expect_lines '^usermode: exited with 0$' 1
            expect_lines 'unknown command' 0
            ;;
        elf)
            expect_status "$status_success"
            expect_lines '^hello from user mode$' 2
            expect_lines '^test elf: ok, [0-9]+ byte image, [1-9] segments mapped W\^X, entry 0x[0-9a-f]+, exited 42 twice, kernel responsive$' 1
            ;;
        elf-malformed)
            expect_status "$status_success"
            expect_lines '^elf-malformed: .* rejected as [A-Za-z]+ ok$' 9
            expect_lines '^initramfs: bad rejected: BadMagic$' 1
            expect_lines '^elf-malformed: an archive.s malformed program is skipped, the valid one installed ok$' 1
            expect_lines '^hello from user mode$' 1
            expect_lines '^test elf-malformed: 6 malformed images and 3 malformed archives rejected, valid image still runs$' 1
            ;;
        timer)
            expect_status "$status_success"
            expect_lines '^test timer: [0-9]+ ticks \([0-9]+ ms at 100 Hz\), tasks polled [1-9][0-9]* and [1-9][0-9]* times in [0-9]+ rounds, ' 1
            ;;
    esac
    if [[ "$arch" == x86_64 && "$session_drive" != screen ]] && ((status == status_success || status == 0)); then
        expect_lines '^Axiom: stack: deepest [0-9]+ of [0-9]+ bytes$' 1
    fi
}

# Sets `image_args` to the arguments that build the loaded session's image.
set_image_args() {
    case "$session_image" in
        normal) image_args=() ;;
        plain) image_args=(--test) ;;
        self) image_args=(--test-case "$case") ;;
        *) image_args=(--test-case "$session_image") ;;
    esac
}

# The images built by this invocation, for cases and repeats that reuse them.
built_image_keys=()
built_image_paths=()
lookup_built_image() {
    local i
    if ((${#built_image_keys[@]} == 0)); then
        return 1
    fi
    for i in "${!built_image_keys[@]}"; do
        if [[ "${built_image_keys[$i]}" == "$1" ]]; then
            echo "${built_image_paths[$i]}"
            return 0
        fi
    done
    return 1
}

# Builds, boots, and checks the session `$session` of `$case`.
run_session() {
    local image image_key reuse_image=0 timeout_secs=$timeout_secs
    if [[ "$case" == linux-batch ]] && ((timeout_secs > 60)); then timeout_secs=60; fi
    if [[ "$session" == smp-stress ]]; then timeout_secs="${AXIOM_TEST_TIMEOUT:-30}"; fi
    load_session "$session"
    set_image_args
    log="target/test-serial-${log_arch}$session.log"
    status=none

    # Otherwise each boot starts from a fresh image.
    case "$case" in
        cpu-start* | futex | timers | udev-set) reuse_image=1 ;;
    esac
    if ((repeats > 1)); then reuse_image=1; fi

    image_key="${image_args[*]+${image_args[*]}}"
    if ((!reuse_image)) || ! image="$(lookup_built_image "$image_key")"; then
        if ! image="$(tools/build-image.sh ${build_args[@]+"${build_args[@]}"} ${image_args[@]+"${image_args[@]}"} | tail -n 1)"; then
            fail_case "image build failed"
            return 0
        fi
        built_image_keys+=("$image_key")
        built_image_paths+=("$image")
    fi

    if [[ "$session_drive" == screen ]] && ! cargo build -q -p framebuffer-dump; then
        fail_case "framebuffer decoder build failed"
        return 0
    fi

    echo "[$session] booting $image (timeout ${timeout_secs}s)" >&2
    run_qemu "$image"
    if [[ "$session_drive" == screen || "$session_disk" == linux-* ]] && ((case_failed)); then
        return 0
    fi
    if ((timed_out)); then
        fail_case "QEMU did not exit within ${timeout_secs}s$timeout_details"
        return 0
    fi

    check_case
}

# Prints the serial log of the session that just failed.
show_serial_log() {
    echo "--- serial log ($log) ---" >&2
    cat "$log" >&2 2>/dev/null || echo "(no serial log)" >&2
    if [[ "$session_drive" == screen && -f "${log%.log}.screen.log" ]]; then
        echo "--- decoded screen ---" >&2
        cat "${log%.log}.screen.log" >&2
    fi
}

# Prints the case's `PASS` line (or records the failure) and its `RESULT`
# line, as described in the header.
finish_case() {
    local boots_run=$1 result=pass line reason

    if ((case_failed)); then
        result=fail
        failed_cases+=("$case")
    else
        echo "PASS [$case]: QEMU exited with status $status"
    fi

    line="RESULT case=$case result=$result boots=$boots_run status=$status seconds=$SECONDS accel=$qemu_accel"
    if [[ "$arch" == x86_64 ]]; then
        line="$line cpus=${case_cpus:-$qemu_cpus}"
        if [[ "$qemu_accel" == tcg ]]; then
            line="$line cpu_thread=multi"
        fi
    fi
    if ((case_failed)); then
        reason="${first_failure//$'\r'/}"
        line="$line reason=${reason//$'\n'/ }"
    fi
    echo "$line"
}

# Runs every boot of `$case`, stopping at the first failing one.
run_case() {
    local boots boot boots_run=0 case_cpus=""
    SECONDS=0
    case_failed=0
    first_failure=""
    boots="$(case_boots "$case")"

    for ((boot = 1; boot <= boots; boot++)); do
        session="$case"
        if ((boot > 1)); then
            session="$case-$boot"
        fi

        boots_run=$boot
        run_session
        if [[ "$arch" == x86_64 && "$status" != none ]]; then
            case_cpus="${case_cpus:+$case_cpus,}$qemu_cpus"
        fi
        if ((case_failed)); then
            show_serial_log
            break
        fi
    done

    finish_case "$boots_run"
}

failed_cases=()
if ((repeats == 1)); then
    for case in ${cases[@]+"${cases[@]}"}; do
        run_case
    done
else
    for case in ${cases[@]+"${cases[@]}"}; do
        for ((repeat = 1; repeat <= repeats; repeat++)); do
            echo "[$case] repeat $repeat/$repeats" >&2
            run_case
            if ((case_failed)); then
                echo "FAILED: $case (repeat $repeat/$repeats)" >&2
                exit 1
            fi
        done
    done
fi

if ((${#failed_cases[@]})); then
    echo "FAILED: ${failed_cases[*]}" >&2
    exit 1
fi
if ((shard_set)); then
    echo "PASS: shard $shard (${#cases[@]} of ${#all_cases[@]} case(s))"
elif ((repeats > 1)); then
    echo "PASS: all ${#cases[@]} case(s) ($repeats repeat(s) each)"
else
    echo "PASS: all ${#cases[@]} case(s)"
fi
