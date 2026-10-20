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
#   shell         scripted serial session (all eight commands), ends with
#                 `reboot`; QEMU status 0
#   user          ring-3 program writes via int 0x80, exits; kernel responsive
#   user-negative bad syscall arguments/handles rejected, ring-3 faults
#                 contained; success (33)
#   elf           ramdisk ELF validated, mapped W^X, prints, exits 42 (33)
#   elf-malformed corrupted ELF images rejected before mapping (33)
#   process       50 spawn/wait/destroy cycles leak nothing; address-space,
#                 stale-handle, and spawn-rights checks (33)
#   handles       duplicate/close/yield syscalls from ring 3 (33)
#   sched         preemption: spinners never freeze the kernel, two spinners
#                 share the CPU, sleepers are not polled, kills leak nothing
#   input         interactive: a thread blocked in `read` stays off the CPU
#                 until the script sends a line, then receives it while the
#                 shell leaves it alone; the shell then takes input and
#                 ends with `reboot`; QEMU status 0
#   fs            RAM file system from ring 3: create, write across page and
#                 block boundaries, seek, read back, truncate, list, append,
#                 duplicates, rename, unlink while open, close; counts at
#                 baseline (33)
#   fs-negative   file rights, kind misuse, path validation, and capacity
#                 exhaustion fail cleanly; counts at baseline (33)
#   spawn         user-space spawn/wait from ring 3: /bin programs run and
#                 crash contained, children hold exactly their grants,
#                 malformed requests and non-programs are refused, cycles
#                 (including a scripted sh) and kills leak nothing (33)
#   block         VirtIO block device on the fixture data disk: binding,
#                 known-sector reads, write/flush/reread, refused requests,
#                 device errors, timeout and malformed-completion recovery
#                 (33)
#   fat           the read-only FAT32 volume at /disk from ring 3: listing,
#                 exact reads across clusters and fragments, names, a /disk
#                 base handle, refused mutations, a program spawned from the
#                 disk, device errors as Io; counts at baseline (33)
#   disk          interactive: M12's ls, cat, and stat on the FAT32 volume
#                 through `sh`, refused writes, and the same image listed on
#                 the host by an independent reader; QEMU status 0
#   fat-write     two boots of one nearly-full, writable FAT32 volume. Boot
#                 1, from ring 3: overwrite, extend, create with exact case,
#                 truncate, mkdir/rmdir, unlink, rename, Busy open files,
#                 disk full, sync, a remount that reads it all back, and a
#                 device failure that degrades the volume; counts at
#                 baseline (33). It ends without a sync; the host check
#                 finds the volume consistent but unclean. Boot 2,
#                 interactive: the volume mounts read-only (not cleanly
#                 unmounted), reads work, writes are refused; status 0
#   edit          the editor from kernel-injected keys, on a nearly-full
#                 writable volume: create, edit, reopen, save as, quit
#                 warnings, temporary names, size limits, and saves that
#                 fail on a full disk, a failing device, and a read-only
#                 volume, each leaving the file unchanged; counts at
#                 baseline (33); the host check finds the volume consistent
#   editor        two interactive boots: `edit` through `sh` with raw keys
#                 (edit, save, then a change discarded with a second
#                 Ctrl-Q), `cat` shows the saved text; after the reboot it
#                 is still there, and the host check passes, clean
#   ipc           channels from ring 3 (the syscall proxy): messages both
#                 ways and in order, limits and refusals that queue nothing,
#                 handle transfers with reduced rights, exhausted tables and
#                 arenas, blocking receives woken by a message or by the
#                 peer's death, queued handles released with their endpoint,
#                 and the wcd service's answers, clean ends, and death;
#                 counts at baseline (33)
#   net           the VirtIO network device from ring 3, against netpeer on
#                 QEMU's dgram netdev: the MAC, exact echoes of short,
#                 minimum, and full-size frames, refusals, `wait_any` on the
#                 device, a 40-frame burst that fills the 16 receive buffers
#                 and then arrives whole and in order, and an injected
#                 malformed completion; counts at baseline (33)
#   netd          the network service (M20) started with the NIC's handle,
#                 driven from ring 3 against netpeer: ARP resolution and
#                 caching, ICMP echo both ways, unreachable and off-network
#                 hosts, timeouts, 14 malformed frames dropped by reason,
#                 refused requests, concurrent clients and their limits, a
#                 failed device reported without spinning and recovered;
#                 counts at baseline (33)
#   dns           DHCP and DNS in the network service (M21) against
#                 netpeer's servers (a 20 s lease): the lease and its
#                 renewal, answers, CNAMEs, the cache and TTL expiry, and
#                 every refusal (NXDOMAIN, no address, server failure,
#                 truncated, oversized, and looping responses, another
#                 ID, silence); exact counters; counts at baseline (33)
#   tcp           the network service's TCP client (M22) against netpeer's
#                 scripted ports: 3,000 bytes echoed, a dropped segment
#                 retransmitted, a 10,000-byte transfer held back by a
#                 closed window and then read whole, a zero window making
#                 sends Busy, refused, silent, and reset ports, invalid
#                 segments dropped and counted, two connections at once and
#                 a third refused, cancellation by closing; counts at
#                 baseline (33)
#   http          `fetch` (M23) against netpeer's HTTP server, on a fresh
#                 writable FAT32 volume: a small resource printed, 20,000
#                 bytes and a chunked body saved and read back exactly, a
#                 body ended by the close, a URL by address replacing a
#                 file; a 404, a
#                 redirect (not followed), oversized heads, conflicting
#                 lengths, bad chunks, a body cut short, a silent server,
#                 and bad URLs all exit 1, leaving no file and no `.part`
#                 and an existing file unchanged; the host lists the saved
#                 files and checks the volume clean; counts at baseline (33)
#   clock         wall-clock time and entropy (M24), two boots with the NIC
#                 and netpeer, QEMU's clock pinned to 2024-02-29 12:00:00
#                 UTC. Boot 1, with RDRAND: `time` from ring 3 at or after
#                 the pinned time, advancing with the ticks and agreeing
#                 with a fresh CMOS reading; `random` filling 256 bytes,
#                 refusing bad lengths and buffers with nothing written, Busy
#                 after 10 failed attempts (injected) and retrying 9;
#                 netd's identifiers from the entropy source. Boot 2,
#                 without RDRAND: `random` Unavailable, netd's identifiers
#                 predictable. Counts at baseline; success (33) each
#   https         HTTPS in `fetch` (M25, M27) against netpeer's TLS server,
#                 two boots with the NIC on a fresh writable volume holding
#                 the test trust anchors. Boot 1, with RDRAND: TLS 1.3
#                 fetches (small, 20,000 bytes saved and read back, by
#                 address, through an intermediate, a body ended by
#                 close_notify; an RSA chain with RSA-PSS and 20,000 bytes
#                 saved, a P-384 chain, a deep chain of five); every bad
#                 server refused by reason (another name, expired, not yet
#                 valid, unknown issuer, bad P-256, RSA, and P-384
#                 signatures, a leaf as CA, six certificates, a TLS
#                 1.2 downgrade, a stream cut without close_notify), a
#                 refused save leaving nothing; HTTPS refused before
#                 connecting with the clock hidden or random failing, HTTP
#                 still working. Boot 2, no RDRAND: HTTPS refused, HTTP
#                 works. Host lists the saved files, volume clean; counts
#                 at baseline; success (33) each
#   route         routing (M26) on the hermetic network: netpeer is the
#                 router, with a host behind it (192.0.2.80) that is also
#                 the lease's DNS server. Ping, lookups, and a TCP echo
#                 reach it through the router, ARP asking only for the
#                 router; an off-link address with nothing behind the
#                 router times out; a silent on-link host is unreachable
#                 (asked for, not routed); non-host addresses have no
#                 route. The peer checks every frame went to the router's
#                 MAC, and no ARP named an off-link address; counts at
#                 baseline (33)
#   ping          interactive: `ping` through `sh` reaches netpeer through
#                 the network service (slot 3), at the address DHCP gave,
#                 and the host behind it as router; an unreachable host,
#                 an address with no route, and bad arguments; `net` shows the lease, and `host` resolves a
#                 name, then from the cache, and refuses a missing and an
#                 invalid one; `nc` echoes a line over TCP and reports a
#                 refused port; `fetch` prints a resource over HTTP and
#                 HTTPS, and from the host behind the router; the object
#                 counts are the same before and
#                 after; QEMU status 0
#   services      waiting on several channels (`wait_any`), endpoints in
#                 messages and the rules that keep them from forming
#                 cycles, and the boot service: concurrent clients, a
#                 killed client, a client that stops reading, the
#                 connection limit, `wc` reaching the running service with
#                 no thread to start its own, and the service's stop;
#                 counts at baseline (33)
#   service       interactive: `wc` through `sh` connects to the running
#                 boot service (slot 2) to count files (and refuses a
#                 directory, a missing file, and no argument); the object
#                 counts are the same before and after; QEMU status 0
#   persist       two interactive boots of one writable FAT32 volume. Boot
#                 1: `sh` creates /disk/notes/hello.txt and a mixed-case
#                 name, removes a file and a directory, syncs, and the
#                 shell reboots; the host lists the exact names and its
#                 check passes, clean. Boot 2: the same content reads back
#                 read-write; status 0
#   userland      interactive: `usermode sh`, then the M12 acceptance
#                 transcript in the user shell (and `date`, on the pinned
#                 clock), `exit` back to the kernel
#                 shell with counts unchanged, and a second sh session;
#                 ends with `reboot`; QEMU status 0
#
# Every case also fails if the build fails, QEMU runs past the timeout, or
# the boot banner does not appear exactly once. Serial logs (the full
# transcript for `shell` and `input`) are kept at target/test-serial-CASE.log.
#
# The shell and input cases talk to the guest through QEMU's `pipe` chardev:
# input goes through a FIFO (target/test-serial-CASE.in) and output is
# written to a regular file that the script polls. Each shell line is sent
# only after the previous prompt appears (or, for `@text` steps, the script
# waits for the text and the prompt printed after it), and every step has
# its own timeout.
#
# Environment:
#   AXIOM_TEST_TIMEOUT  seconds before QEMU is killed, per case (default: 60)
#   AXIOM_STEP_TIMEOUT  seconds to wait for each shell prompt or expected text
#                       (default: 30)
#   QEMU, OVMF_CODE, OVMF_VARS
#                       see tools/qemu-env.sh
set -euo pipefail

repo_root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$repo_root"
# shellcheck source=tools/qemu-env.sh
source tools/qemu-env.sh

# isa-debug-exit maps a guest write of v to host status (v << 1) | 1, so the
# kernel's ExitCode::Success (0x10) becomes 33 and ExitCode::Failure (0x11) 35.
readonly status_success=33
readonly status_failure=35
readonly all_cases=(boot breakpoint panic page-fault double-fault memory heap-oom timer shell user user-negative elf elf-malformed process handles sched input fs fs-negative spawn userland block fat disk fat-write persist edit editor ipc service services net netd dns tcp http clock https route ping)

build_args=()
cases=()
for arg in "$@"; do
    case "$arg" in
        --release) build_args+=(--release) ;;
        boot | breakpoint | panic | page-fault | double-fault | memory | heap-oom | timer | shell | user | user-negative | elf | elf-malformed | process | handles | sched | input | fs | fs-negative | spawn | userland | block | fat | disk | fat-write | persist | edit | editor | ipc | service | services | net | netd | dns | tcp | http | clock | https | route | ping) cases+=("$arg") ;;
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
step_timeout_secs="${AXIOM_STEP_TIMEOUT:-30}"
if ! [[ "$step_timeout_secs" =~ ^[1-9][0-9]*$ ]]; then
    echo "error: AXIOM_STEP_TIMEOUT must be a positive integer" >&2
    exit 2
fi
readonly shell_prompt="axiom> "
# UDP ports for the network cases: QEMU's end and netpeer's (as in
# prepare_network_args).
readonly guest_port=47201
readonly peer_port=47202

resolve_qemu_env
# The shared FAT32 volume is rebuilt once per run (prepare_data_disk).
rm -f target/test-fat-disk.img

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

# How many boots a case takes; each boot after the first is the session
# `CASE-N`, on the same data disk.
case_boots() {
    case "$1" in
        fat-write | persist | editor | clock | https) echo 2 ;;
        *) echo 1 ;;
    esac
}

# Whether $session is driven over serial.
interactive() {
    case "$session" in
        shell | input | userland | disk | persist | persist-2 | fat-write-2 | editor | editor-2 | service | ping) return 0 ;;
        *) return 1 ;;
    esac
}

# Whether $session gets the NIC and netpeer.
needs_network() {
    case "$session" in
        net | netd | dns | tcp | http | clock | clock-2 | https | https-2 | route | ping) return 0 ;;
        *) return 1 ;;
    esac
}

# Boots $image with serial captured to $log; interactive sessions are
# driven over serial. Sets `status` and `timed_out`.
run_qemu() {
    local image=$1 marker="$log.timed-out" pipe_base="${log%.log}"
    local serial_args=(-serial "file:$log")
    rm -f "$log" "$marker"
    if interactive; then
        rm -f "$pipe_base.in" "$pipe_base.out"
        mkfifo "$pipe_base.in"
        : >"$pipe_base.out"
        # Read-write, so opening the FIFO never blocks.
        exec 4<>"$pipe_base.in"
        serial_args=(-chardev "pipe,id=com1,path=$pipe_base" -serial chardev:com1)
    fi
    # `block` and `shell` test the block layer on a fresh, writable copy of
    # the fixture disk; `fat-write`, `persist`, and `http` get a fresh, writable FAT32
    # volume that their later boots keep; every other case shares the
    # read-only FAT32 volume, built once per run.
    case "$session" in
        block | shell) prepare_data_disk fixture "target/test-disk-$case.img" "$image" ;;
        fat-write | edit) prepare_data_disk fat-full "target/test-disk-$case.img" "$image" ;;
        persist | editor | http) prepare_data_disk fat-rw "target/test-disk-$case.img" "$image" ;;
        https | ping) prepare_data_disk fat-tls "target/test-disk-$case.img" "$image" ;;
        clock-2) prepare_data_disk fat target/test-fat-disk.img "$image" ;;
        *-[2-9]) prepare_data_disk keep "target/test-disk-$case.img" "$image" ;;
        *) prepare_data_disk fat target/test-fat-disk.img "$image" ;;
    esac
    prepare_firmware_vars "target/test-ovmf-vars-$session.fd"
    # The network cases get a VirtIO NIC whose only neighbor is netpeer,
    # over QEMU's dgram netdev on 127.0.0.1 (ADR 0023).
    local net_args=() peer_pid=""
    if needs_network; then
        cargo build -q -p netpeer
        # The `dns` case sees a lease renewed: a 20 s lease renews at 10 s.
        # The `route` case's DNS server is the host behind the router.
        local lease=3600 dns=10.0.2.2
        if [[ "$session" == dns ]]; then
            lease=20
        fi
        if [[ "$session" == route ]]; then
            dns=192.0.2.80
        fi
        target/debug/netpeer --listen "127.0.0.1:$peer_port" --guest "127.0.0.1:$guest_port" \
            --log "target/test-netpeer-$session.log" --seconds "$timeout_secs" --lease "$lease" \
            --dns "$dns" &
        peer_pid=$!
        prepare_network_args
        net_args=("${network_args[@]}")
    fi
    # Every session sees the same date (ADR 0028), and its RTC follows QEMU's
    # virtual clock like the kernel's ticks, not the host's; `clock-2` and
    # `https-2` run on a CPU without RDRAND.
    local cpu_args=("${qemu_cpu_args[@]}")
    if [[ "$session" == clock-2 || "$session" == https-2 ]]; then
        cpu_args=(-cpu qemu64)
    fi
    "$qemu" \
        "${qemu_machine_args[@]}" \
        "${cpu_args[@]}" \
        -rtc base=2024-02-29T12:00:00,clock=vm \
        "${firmware_vars_args[@]}" \
        -drive "format=raw,file=$image" \
        "${data_disk_args[@]}" \
        ${net_args[@]+"${net_args[@]}"} \
        -display none \
        -monitor none \
        "${serial_args[@]}" \
        -device isa-debug-exit,iobase=0xf4,iosize=0x04 \
        </dev/null &
    qemu_pid=$!
    (
        sleep "$timeout_secs"
        touch "$marker"
        kill "$qemu_pid" 2>/dev/null
    ) >/dev/null 2>&1 &
    watchdog_pid=$!

    if interactive; then
        shell_transcript="$pipe_base.out"
        case "$session" in
            shell) drive_shell ;;
            input) drive_input ;;
            userland) drive_session "${userland_steps[@]}" ;;
            disk) drive_session "${disk_steps[@]}" ;;
            persist) drive_session "${persist_steps[@]}" ;;
            persist-2) drive_session "${persist_reboot_steps[@]}" ;;
            fat-write-2) drive_session "${unclean_steps[@]}" ;;
            editor) drive_session "${editor_steps[@]}" ;;
            editor-2) drive_session "${editor_reboot_steps[@]}" ;;
            service) drive_session "${service_steps[@]}" ;;
            ping) drive_session "${ping_steps[@]}" ;;
        esac
    fi

    status=0
    wait "$qemu_pid" || status=$?
    qemu_pid=""
    stop_background
    if [[ -n "$peer_pid" ]]; then
        # Frames QEMU sent just before exiting may still be queued: a quit
        # frame behind them lets the peer handle them and log its totals. A
        # peer that already quit on the guest's own frame ignores this one.
        if ! target/debug/netpeer --quit "127.0.0.1:$peer_port"; then
            kill "$peer_pid" 2>/dev/null || true
        fi
        wait "$peer_pid" 2>/dev/null || true
    fi
    if interactive; then
        exec 4>&-
        mv "$pipe_base.out" "$log"
        rm -f "$pipe_base.in"
    fi
    timed_out=0
    if [[ -f "$marker" ]]; then
        timed_out=1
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
readonly userland_steps=(
    'k:objects'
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

# The M14 acceptance: M12's tools on the FAT32 volume, through `sh`.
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

# The M15 acceptance, boot 1: create, write, and remove on the volume
# through `sh`, then `sync`; the kernel shell's `reboot` ends the boot.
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

# The M16 acceptance, boot 1: edit a file on the disk with raw keys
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

# The service through `sh`: `wc` connects to the boot service (M18), sends
# it a file over its own channel, and prints the answer; the kernel shell's
# object counts before and after.
readonly service_steps=(
    'k:objects'
    's:usermode sh'
    'u:wc /disk/notes/todo.txt'
    'u:wc /disk/big.bin'
    'u:wc /disk'
    'u:wc /disk/nope.txt'
    'u:wc'
    'x:exit'
    'k:objects'
)

# `ping` through `sh` (M20): the network service in slot 3 reaches
# netpeer, and the host behind it as router (M26); the kernel shell's
# object counts before and after.
readonly ping_steps=(
    'k:objects'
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
            r | q) ;;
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

check_case() {
    expect_lines '^Axiom: booted$' 1
    case "$session" in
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
            expect_lines '^Axiom 0\.5\.0$' 1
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
            expect_lines '^objects: 6/64 handles in use \(console 1, task 1, memory 1, channel 1, process 1, thread 0, address space 0, file 0, directory 1, net device 0\); 9 objects live$' 1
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
            # M12's ls, cat, and stat on known files from the data image.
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
            # The M12 acceptance transcript.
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
            # The pinned clock (ADR 0028), a few seconds after boot.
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
            expect_lines '^objects: 6/64 handles in use \(console 1, task 1, memory 1, channel 1, process 1, thread 0, address space 0, file 0, directory 1, net device 0\); 9 objects live$' 2
            local frames
            frames="$(clean_log | grep -a -E '^memory: ' | grep -a -o -E '[0-9]+/[0-9]+ frames in use' | sort -u | wc -l | tr -d ' ' || true)"
            if ((frames != 1)); then
                fail_case "frames in use differ between the two mem reports"
            fi
            # Only the boot service's address space (ADR 0021).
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
            expect_lines '^sched: a console reader keeps the input between reads, until it is reaped$' 1
            expect_lines '^sched: read rejects bad handles, rights, and buffers before blocking$' 1
            expect_lines '^sched: SSE raises #UD and x87 raises #NM in ring 3, both contained$' 1
            expect_lines '^test sched: ok, counts at baseline after every step$' 1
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
            expect_lines '^(axiom[$>] )*fat-write: .* ok$' 63
            expect_lines '^test fat-write: 63 checks passed$' 1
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
            expect_lines '^(axiom[$>] )*netd: .* ok$' 29
            expect_lines '^test netd: 29 checks passed$' 1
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
            expect_lines '^objects: 9/64 handles in use \(console 1, task 1, memory 1, channel 2, process 2, thread 0, address space 0, file 0, directory 1, net device 1\); 15 objects live$' 2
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
                expect_lines '^(axiom[$>] )*clock: .* ok$' 11
                expect_lines '^test clock: 11 checks passed \(RDRAND\)$' 1
            else
                expect_lines '^Axiom: entropy: none \(no RDRAND\)$' 1
                expect_lines '^(axiom[$>] )*clock: .* ok$' 7
                expect_lines '^test clock: 7 checks passed \(no RDRAND\)$' 1
            fi
            expect_peer_lines 'dhcp discover -> offer 10.0.2.15' 1
            expect_clean_peer
            ;;
        tcp)
            expect_status "$status_success"
            expect_lines '^(axiom[$>] )*tcp: .* ok$' 20
            expect_lines '^test tcp: 20 checks passed$' 1
            expect_lines 'KERNEL PANIC' 0
            # The peer's side of every connection.
            expect_peer_lines 'tcp syn to 7 from [0-9]+ -> syn-ack \(guest mss 1460\)' 3
            expect_peer_lines 'tcp closed \(port 7, 3000 bytes in, 3000 out\)' 1
            expect_peer_lines 'tcp lossy: dropped seq 0 len 21' 1
            expect_peer_lines 'tcp lossy: retransmission seq 0 len 21' 1
            expect_peer_seen 'tcp window 0 from guest'
            expect_peer_seen 'tcp window open from guest'
            expect_peer_lines 'tcp bulk: 10000 bytes sent' 1
            expect_peer_lines 'tcp closed \(port 19, 0 bytes in, 10000 out\)' 1
            expect_peer_lines 'tcp syn to 9999: refused' 1
            expect_peer_lines 'tcp syn to 2002: ignored' 3
            expect_peer_lines 'tcp reset: sent rst' 1
            expect_peer_lines 'tcp invalid: sent 4 invalid segments' 1
            expect_peer_lines 'tcp closed \(port 2003, 2 bytes in, 3 out\)' 1
            expect_peer_lines 'tcp rst from guest \(port 7\)' 2
            expect_peer_lines 'tcp syn to 2004 from .*' 1
            expect_clean_peer
            ;;
        dns)
            expect_status "$status_success"
            expect_lines '^(axiom[$>] )*dns: .* ok$' 21
            expect_lines '^test dns: 21 checks passed$' 1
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
            expect_lines '^(axiom[$>] )*services: .* ok$' 42
            expect_lines '^test services: 42 checks passed$' 1
            expect_lines '^1 3 13 disk/notes/todo.txt$' 1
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
            expect_lines '^objects: 6/64 handles in use \(console 1, task 1, memory 1, channel 1, process 1, thread 0, address space 0, file 0, directory 1, net device 0\); 9 objects live$' 2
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
        spawn)
            expect_status "$status_success"
            # Shell prompts have no newline, so a check line may follow one.
            expect_lines '^(axiom[$>] )*spawn: .* ok$' 45
            expect_lines '^test spawn: 45 checks passed$' 1
            expect_lines 'hello from user mode$' 24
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
}

failed_cases=()
for case in "${cases[@]}"; do
    case_failed=0
    boots="$(case_boots "$case")"
    for ((boot = 1; boot <= boots; boot++)); do
        session="$case"
        if ((boot > 1)); then
            session="$case-$boot"
        fi
        log="target/test-serial-$session.log"
        # Interactive boots of a multi-boot case run the `disk` image: the
        # kernel shell, with nothing else.
        case "$session" in
            boot) image_args=(--test) ;;
            persist | persist-* | fat-write-* | editor | editor-* | service | ping) image_args=(--test-case disk) ;;
            *) image_args=(--test-case "$case") ;;
        esac

        if ! image="$(tools/build-image.sh ${build_args[@]+"${build_args[@]}"} "${image_args[@]}" | tail -n 1)"; then
            fail_case "image build failed"
        else
            echo "[$session] booting $image (timeout ${timeout_secs}s)" >&2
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
            break
        fi
    done

    if ((case_failed)); then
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
