# Axiom status

## Current milestone
M22 — TCP client: complete

## Verified
- **Prerequisites** (on `f5444f9`): `docs/status.md` recorded M21 complete (commit `a877b74`), with `dns`, `netd`, and `ping` passing on macOS and in the Ubuntu 24.04 container. `netd` takes its address from DHCP and resolves names. The post-M21 revision asked for TCP as a host-tested state machine and for an ADR on the stream's data path.
- **Acceptance — `tools/test-serial.sh tcp`:** pass (33), 20 checks, driven from ring 3 through a syscall proxy against `netpeer`'s scripted TCP endpoint (`10.0.2.2`).
  - **Exchange:** `OPEN` to port 7 is answered `Ok` with MSS 1460 and a port of at least 49152. 3,000 bytes (three segments, sent in 250-byte messages) come back exactly. After `SHUTDOWN`: `CLOSE Ok`, then the channel closes (`PeerClosed`). Counters: 1 opened, 1 established, 0 retransmissions, 0 invalid.
  - **Loss:** port 2000 drops the first data segment. The guest retransmits it after its timeout, and the 21 bytes come back whole; exactly 1 retransmission. Peer log: `tcp lossy: dropped seq 0 len 21`, then `tcp lossy: retransmission seq 0 len 21`.
  - **Receive backpressure:**
    - port 19's 10,000 bytes, unread for 100 ticks, stop at exactly 4 × 255 + 4,096 = 5,116 bytes (the channel's queue and the receive buffer);
    - the guest's window closes (`tcp window 0 from guest`);
    - reading lets all 10,000 bytes through in order (`tcp window open from guest`), then `CLOSE Ok`.
  - **Failures:**
    - port 9999 is `Refused` (its channel closed);
    - port 2002 is `TimedOut` after at least 300 ticks, by the request's deadline (three SYNs);
    - port 2001's RST ends the connection with `CLOSE Reset`;
    - port 2003's four invalid segments are dropped and counted (`invalid` +4), and the connection carries on to `ok` and `CLOSE Ok`. The four: out of the window, a RST outside it, an ACK of unsent data, and a RST in the window but not at its edge;
    - counters: 1 refused, 1 timed out, 1 reset.
  - **Limits and cancellation:** two connections to port 7 at once each carry their own data; a third `OPEN` is `Busy` (no SYN sent). Closing both channels aborts both (`aborted` +2, two RSTs in the peer's log), and every slot is freed.
  - **Send backpressure:** port 2004 accepts with a zero window. The 4,096-byte send buffer (16 messages of 250) and the channel's queue (4) fill, and the 21st send is `Busy`, not a hang.
  - **Afterwards:** stopping the service closes its clients' channels, and every count is back at its baseline.
  - **The peer's log** (checked by the harness): three SYNs to port 7, `tcp closed (port 7, 3000 bytes in, 3000 out)`, the lossy and bulk lines, the refusal, three ignored SYNs, the reset, the invalid segments, `tcp closed (port 2003, 2 bytes in, 3 out)`, two RSTs from the guest, the zero-window SYN, and nothing bad.
- **`tools/test-serial.sh ping`** (interactive): pass (0).
  - The M20 and M21 steps.
  - `nc peer.axiom.test 7 hello over tcp` prints `hello over tcp`.
  - `nc 10.0.2.2 9999` prints `nc: 10.0.2.2 9999: connection refused` and exits 1.
  - `net` shows a `tcp:` counters line.
  - The peer's log shows `tcp closed (port 7, 15 bytes in, 15 out)` and the refusal.
- **A race CI found:** the first full CI run failed `ping` once. `nc 10.0.2.2 9999` printed `the network service: Busy`, because `nc` sent `OPEN` before `netd` had taken its connect message. Until then, its channel's other end sits in the connect endpoint's queue, and the transfer rules (X5) refuse to send an endpoint to it. `nc` now retries a request carrying an endpoint while it is `Busy` (bounded, 100 ticks). The `ping` case then passed three times in a row, and in every run since.
- **`netd` (M20's case):** passes with 4 clients (the 5th connection refused), since two of `wait_any`'s handles now go to connections.
- **Other cases:** unchanged. M20's malformed set's "unsupported protocol" frame is now protocol 99, since TCP is parsed.
- `cargo test --workspace --exclude kernel` — pass, 315 host tests (295 before):
  - `net-stack` 44 (14 new):
    - 13 TCP tests: parsing, the handshake and MSS, sending within the window, in-order receiving and the window, retransmission with backoff and its bound, SYN timeouts and refusals, invalid segments, active, passive, and simultaneous closes, abort, wraparound, persist probes, and 20,000 damaged segments;
    - 1 test of the stack's TCP delivery and `send_ipv4`;
  - `net-protocol` 8 (1 new): `OPEN`, `CONNECTIONS`, and their replies;
  - `netpeer` 16 (5 new): the guest's own `tcp::Connection` run against the endpoint (echo and close, loss, bulk within the window, refusal, reset, silence, invalid segments, zero-window probes until `TimedOut`, and bad segments).
- **Mutation checks** (run alone, each applied by script, which asserts that its replacement matched, then reverted; the tests pass again):
  - **`net-stack` TCP:**
    - the window check skipped, any in-window RST resetting, or an ACK of unsent data taken → `invalid_segments_are_dropped_and_answered`;
    - data after a gap taken → `receiving_is_in_order_and_bounded_by_the_buffer`;
    - retransmissions unbounded → `an_unanswered_syn_times_out_and_a_rst_refuses`;
    - no backoff → `lost_segments_are_retransmitted_with_backoff_then_given_up`;
    - the peer's window ignored, or no window probe → `a_closed_window_is_probed_then_given_up`;
    - the checksum ignored → `segments_are_parsed_strictly`.
  - **`netd`** (each makes `tcp` fail):
    - received data dropped when the client's queue is full;
    - the channel read without room in the send buffer (`never Busy`);
    - a closed channel not cancelling its connection.
  - **Leftovers:** afterwards the tree was searched for every mutation's text; none was left.
- **Final runs:**
  - `cargo clean`, then `tools/ci.sh all` — exit 0: layout ok, fmt, metadata, 33 clippy runs (the workspace plus all 32 kernel test features), 315 host tests, the release image, and 36/36 QEMU cases (`tcp` new).
  - `tools/test-serial.sh --release` — 36/36, run before the smoke test's `netpeer` log change. Its five network cases were run again after it in release: pass.
  - **Ubuntu 24.04 container matching the CI runner** (QEMU 8.2.2, Ubuntu OVMF; a fresh copy without `target/`, run with nothing else editing the tree): `tools/ci.sh all` exit 0 — layout ok, 33 clippy runs, 315 host tests, 36/36 QEMU cases. Firmware frames appeared before the guest in 5 network logs, classified as such.
  - **Boot archive:** byte-identical on both hosts (19 programs): SHA-256 `1474ae89…f471c5`.
- **Interactive smoke test:**
  - **`tools/run-qemu.sh --net`**, driven through stdin:
    - boot starts `wcd` and `netd`; `objects` shows `9/64 … 15 objects live`, and `mem` 625 frames in use;
    - in `usermode sh`:
      - `nc peer.axiom.test 7 smoke test line` prints the line back;
      - `nc 10.0.2.2 19` prints the 10,000 bulk bytes (the peer's log shows the window closing and reopening twice);
      - `nc 10.0.2.2 2001 x` prints `connection reset`;
      - `net` shows `tcp: 3 opened, 3 established, 0 refused, 1 reset, …`;
    - after `exit`, `objects` and the 625 frames are unchanged; `reboot`;
    - the peer was stopped when the script ended.

  No panic.
  - **What it found:** after the reset port's RST, the guest's second segment (the newline, already in flight) reached the peer, which logged it as `bad tcp … data for no connection`. That is normal TCP, not a guest error, so `netpeer` now logs it as `tcp late data for a closed connection`. The final runs below include the change.
- **Reviewed against `docs/ARCHITECTURE.md`:**
  - **§3:** TCP runs in the user-space network service, and the kernel did not change.
  - **§6:** each connection is a channel with typed messages, bounded queues, backpressure both ways, cancellation by closing, and a defined end (`CLOSE` with a status); shared memory is still absent.
  - **§13:** the new code is in documented areas; no layout change.

## Changed
- `system/networking/stack/src/tcp.rs`, `tcp/tests.rs` — new: the TCP client.
- `system/networking/stack/src/lib.rs`, `ipv4.rs`, `tests.rs` — TCP delivery to bound ports, `send_ipv4`, a public `resolve`, `set_mac`; tests.
- `system/networking/stack/src/dns.rs` — `Resolver::reseed`.
- `protocols/network/src/lib.rs`, `tests.rs` — `OPEN`, `CONNECTIONS`, statuses 13–14, `stream`, `OpenReply`, `TcpState`, `TcpCounters`, `ConnectionsReply`.
- `system/networking/netd/src/connections.rs` — new: connections on their own channels.
- `system/networking/netd/src/main.rs` — 4 clients and 2 connections in the wait set; `OPEN` with its handle; `CONNECTIONS`; the service as a constant static filled in place.
- `system/utilities/nc/` — new program (its endpoint-carrying request retried while `Busy`).
- `system/utilities/net/src/main.rs` — TCP counters and connections.
- `tools/netpeer/src/tcp.rs` — new: the TCP endpoint; tests.
- `tools/netpeer/src/main.rs`, `ip.rs` — TCP routed to the endpoint; `check_header`; the malformed set's protocol 99.
- `kernel/src/tests/tcp.rs` — new: the `tcp` case.
- `kernel/src/tests/netclient.rs` — connection helpers.
- `kernel/src/tests/netd.rs` — 4 clients.
- `kernel/src/tests/mod.rs`, `tests/proxy.rs`, `kernel/Cargo.toml` — `test-tcp`.
- `tools/test-serial.sh` — the `tcp` case; `nc` in `ping`; `expect_peer_seen`.
- `tools/build-image.sh` — ships `nc`.
- `Cargo.toml`, `Cargo.lock` — `user-nc`.
- `docs/adr/0026-tcp-and-connection-channels.md` — new.
- `docs/adr/0024-the-network-service.md` — 4 clients (amended).
- `docs/adr/0023-test-network-topology.md` — M22's endpoint done.
- `docs/invariants.md` — N1 and N2 extended, N5 new.
- `README.md` — `nc`, TCP, the cases, and the layout.
- `docs/status.md` — this ledger.

## Decisions
All recorded in [ADR 0026](adr/0026-tcp-and-connection-channels.md):
- **TCP is a host-tested state machine in `net-stack`** that returns segments.
  - 4 KiB buffers each way;
  - strict validation with challenge ACKs (RFC 5961);
  - in-order receiving;
  - one retransmission timer with backoff and a bound;
  - bounded zero-window probes;
  - client-side only.
- **A channel per connection.** `OPEN` carries the service's end; typed `DATA`, `SHUTDOWN`, and `CLOSE` messages carry the stream. Protocol version 1 is extended: operations 6–7 and statuses 13–14 are new, and only `OPEN` carries a handle.
- **Backpressure both ways** through the channel queues and the TCP window; delivery is retried every tick while the client's queue is full.
- **Bounds:** 2 connections and 4 clients (`wait_any`'s 8 handles); the service's state is one constant static.
- **Dependencies:** no external crates. New workspace crate: `user-nc`.

## Known limitations
- **Two connections, 4 KiB buffers,** and low throughput: several copies per byte, and per-tick polling.
- **Client-side TCP only:** no congestion control beyond backoff, no SACK, timestamps, or window scaling, and no RST for segments to no connection.
- **A blocked cancellation:** a connection whose send buffer is full against a closed window does not see its client close the channel; it ends when its window probes time out (about 31 s).
- **Fewer clients:** the network service serves 4 clients (it was 6).
- **No routing:** servers must be on the local network.
- **GitHub CI:** hasn't run M22 yet (not pushed).

## Next milestone
M23 — HTTP client and curl-like program, as specified in `docs/BUILD_SPEC.md`; not started.

## Since M12: source layout (not a milestone)
- **What changed:** the repository now follows the source layout in `docs/ARCHITECTURE.md` §13, and CI enforces it. No behavior changed.
  - **Crates moved out of `crates/`** with `git mv`; package names unchanged:
    - into `kernel/`: the kernel crate, plus `kernel/handle-table` and `kernel/object-arena`;
    - `protocols/kernel-abi` (`abi`);
    - into `system/`: `filesystem/vfs`, `process/elf-check`, `process/initramfs`, `shell/core` (`shell-core`), `shell/sh` (`user-sh`), and `utilities/<name>` (`user-<name>`);
    - `runtime/native` (`user-runtime`);
    - into `tools/`: `boot-image` and `mkinitramfs`.
  - **Kernel modules are subsystem directories** under `kernel/src/`:
    - `boot/` (the bootloader configuration and `kernel_main`, out of `main.rs`);
    - `memory/`;
    - `scheduler/` (with `clock` and `task`);
    - `objects/`;
    - `syscall/`: dispatch and validation helpers, split out of `usermode.rs`, plus `console`, `handles`, `fs`, and `process` syscalls;
    - `process/` (with `loader` and `usermode`);
    - `console/` (with the recovery `shell`);
    - `filesystem/`;
    - `tests/` (the QEMU cases, formerly `qemu_tests`).
  - **Enforcement:** `tools/check-layout.sh` is the first step of `tools/ci.sh`. It checks:
    - the documented top-level and second-level directories;
    - subsystem-only `kernel/src`, and the known architectures;
    - that workspace members and packages agree;
    - BUILD_SPEC rule 8 (no assembly or `x86_64` crate outside `kernel/src/arch/`).
  - **Documentation:**
    - `AGENTS.md` gains a "Source layout" section;
    - `ARCHITECTURE.md` §13 lists every area and the rules;
    - the README, `BUILD_SPEC.md`, invariants, ADRs, and this ledger use the new paths. `docs/archive/` is left as a historical record.
- **Verified:**
  - **Layout check:** passes, and fails as intended on an undocumented kernel subsystem, a stray `kernel/src/*.rs`, an undocumented `system/` area, and assembly outside `arch/` (each tried and reverted, also under `/bin/bash` 3.2).
  - **Clean build:** `tools/ci.sh all` exits 0 (layout ok, 22 clippy runs, 135 host tests, 21/21 QEMU cases), and `tools/test-serial.sh --release` passes 21/21.
  - **Boot archive:** the hash changed to `71911203…61dc`, because panic locations embed the new relative source paths (for example `system/shell/core/src/editor.rs`).
  - **Ubuntu 24.04 container:** `tools/ci.sh all` exit 0 (layout ok, 22 clippy runs, 135 host tests, 21/21 QEMU cases), with the same archive hash as macOS.

## History
- M0 — reproducible project scaffold: complete (commit `3f655f5`)
- M1 — serial boot proof: complete (commit `1fb7770`)
- M2 — exception and panic foundation: complete (commit `91aafc1`)
- M3 — memory foundation: complete (commit `efc81cc`); `BUILD_SPEC.md` then revised for M4–M7 (commit `c66916c`)
- M4 — timer and cooperative execution: complete (commit `6145e1f`); no post-M4 plan revision
- M5 — interactive serial shell: complete (commit `4c11799`); `BUILD_SPEC.md` then revised, splitting the old M7 into M7 and M8 (commit `f487393`)
- M6 — typed objects and handles: complete (commit `a9415ac`); Axiom 0.1 reached; `BUILD_SPEC.md` then revised for the post-0.1 horizon (M7, M8)
- After 0.1: CI and tag-driven releases added (`tools/ci.sh`, `.github/workflows/`, [ADR 0008](adr/0008-ci-and-releases.md)). `tools/ci.sh all` verified on macOS (checks) and in an Ubuntu 24.04 container matching the CI runner (all checks, and QEMU 8.2.2 with Ubuntu OVMF, 9/9 cases)
- `v0.1.0` tagged (annotated) on `9f7168e` and pushed, which triggers the release workflow
- `BUILD_SPEC.md` replaced by the post-0.1 roadmap (M7–M23, release horizons 0.2–0.4), with the 0.1 plan archived at `docs/archive/BUILD_SPEC-0.1.0.md`
- M7 — ring 3 and validated syscall boundary: complete (commit `4122abf`); no post-M7 plan revision
- M8 — validated static ELF program: complete (commit `e92a6ef`); `BUILD_SPEC.md` then revised for M7–M8 lessons (M9, M10, M12 tightened)
- M9 — process and address-space objects: complete (commit `fce992f`); `BUILD_SPEC.md` then revised (M10 rewritten around M9's single-running-thread model; M12 adds user `spawn`/`wait` syscalls)
- M10 — preemptive user scheduling and blocking waits: complete (commit `c8c4b76`); no post-M10 plan revision; its console-input ownership defect fixed during M11
- M11 — VFS and writable RAM filesystem: complete (commit `0527fad`); `BUILD_SPEC.md` then revised for M10–M11 lessons (M12 gains user `spawn`/`wait` details, program location choice, recovery-console handoff, and resource limits; M14 gains file-system identity, an I/O error code, and name limits; M13, M16, and M22 account for non-preemptible syscalls, console ownership, and the missing user heap)
- M12 — initramfs userland and user-space shell: complete (commit `65df41a`); `BUILD_SPEC.md` then revised for M12 lessons (M13 inherits the single-frame allocator, the frozen kernel half, and the one-disk runners; M14 weighs a mount point against a separate root handle for M12's tools; M15 decides flushing and builds on the `userland` harness; M16, M18, and M22 account for the program-size limit, raw console input, and handle passing)
- M13 — PCI, DMA, and VirtIO block device: complete (commit `42d3b24`); `BUILD_SPEC.md` then revised for M13 lessons (M14 inherits the polled block API, the `FS`/`BLOCK` lock order and latency, a per-run shared FAT image, and fixed-time image building; M15's multi-boot cases reuse one disk; M17 shares the VirtIO transport and needs multiple in-flight chains and a receive poller)
- M14 — read-only FAT32 data filesystem: complete (commit `9102f07`); `BUILD_SPEC.md` then revised for M14 lessons (M15 inherits a read-only-minded backend: caches, cursor, chain memo, and location ids to keep exact; open-file unlink semantics; writable per-case disks; two write gates; long names for new files; FAT copies and FSInfo; a nearly-full fixture for disk-full tests)
- M15 — writable FAT32 and persistence: complete (commit `3e09cae`); `BUILD_SPEC.md` then revised for M15 lessons (M16 inherits a rename-based save that is `Busy` over an open file and has a crash window between its two steps, explicit `sync` for durability, distinct `NoSpace`/`Io`/`Unsupported` failures with deterministic triggers, and a multi-boot harness that needs a raw-keystroke step kind; M23 must reject trees FAT cannot represent; new notes on OVMF's `NvVars`, `fatfs` quirks, and stale copied build artifacts)
- M16 — user-space text editor: complete (commit `875ac3a`); `BUILD_SPEC.md` then revised for M16 lessons and the IPC decision: a new M17 (channel IPC with handle transfer, proven by a user-space service) precedes networking, which becomes M18–M23 with Git at M24; 0.3 is reached and 0.4 now includes IPC; M17 inherits the reserved `Channel` kind, spawn-time delegation, the release-batch bound, fixed arena and handle-table sizes, the no-lost-wakeup rule, and the next ABI numbers (syscall 20, error 18); new notes on testing user programs from kernel code, `Region`, typed-ahead keys, raw-key harness steps, and `grep` under `pipefail`
- M17 — channel IPC and a first user-space service: complete (commit `7add3af`); `BUILD_SPEC.md` then revised for M17 lessons and the network-stack decision: the VirtIO-net driver stays kernel-resident and the stack from Ethernet up runs as a user-space network service; a new M18 (waiting on several channels, endpoint transfer without leaking cycles, reaching a long-lived service, and a multi-client service) precedes it, so networking becomes M19–M24 and Git M25; M19 hands frames to the service through a handle, and M20–M22 build the stack as `system/networking` libraries and a service; new notes on testing blocking syscalls, exhausting the arena, adding object kinds, and duplicated checks in mutation tests
- M18 — waiting on several channels, endpoint transfer, and a multi-client service: complete (commit `fe1d04c`); `BUILD_SPEC.md` then revised for M18 lessons (M19 inherits `wait_any`'s readiness and wake contract for its frame handle, the 256-byte message limit that rules out frames over channels, boot services as the way to start the network service, the block driver's lessons, and the next ABI numbers, syscall 24 and error 20; M20 decides between a second services slot and a broker; new notes on testing counts in both directions, proving a path by making the other impossible, boot services in interactive images only, and relative timeouts)
- M19 — VirtIO network device, bounded packet buffers, and frames for a user-space service: complete (commit `aa71e47`); `BUILD_SPEC.md` then revised for M19 lessons (M20 inherits a kernel-held `NetDevice` handle that boot services cannot yet be granted, non-blocking frame syscalls with no wait for transmit room, a per-tick poll while waiting, a failed device that nothing re-initializes outside test kernels, `netpeer` speaking only the M19 test EtherType, a NIC attached to the `net` session only, and the next ABI numbers, syscall 27, error 20, and kind 11; M20 gains starting the service with the device grant, `netpeer`'s ARP and ICMP, and the harness's NIC for its cases; M21 and M22 use `netpeer`'s servers per ADR 0023; new notes on checking simulated devices against QEMU, testing pools whole, sentinel-free virtqueue chains, the test network, and the shell's `objects` line for new kinds)
- M20 — the network service: Ethernet, ARP, IPv4, and ICMP (`ping`): complete (commit `411a303`); `BUILD_SPEC.md` then revised for M20 lessons (M21 inherits `netd`, `net-stack`, and `net-protocol` version 1 to extend, a static address in a fixed stack configuration, no IPv4 broadcast or routing, the one-request-per-client model, 256-byte messages, full grant slots, `netpeer` rejecting UDP until it gains DHCP and DNS servers, and the next ABI numbers, syscall 28, error 20, and kind 11; M22 must choose a data path for byte streams; new notes on firmware frames before the guest, peer commands in the guest's traffic, testing a service from a test kernel, handle-transfer copies, and the boot-service table)
- M21 — UDP, DHCP, and DNS: complete (commit `a877b74`); `BUILD_SPEC.md` then revised for M21 lessons (M22 inherits protocol layers as host-tested state machines, an address from DHCP that can come and go, names from `RESOLVE`, no routing, a protocol that cannot carry a stream, `netd`'s state in a `Static`, `netpeer` rejecting TCP until it gains its endpoint, and the next numbers: syscall 28, error 20, kind 11, protocol operation 6, status 13; M22 decides the stream's data path in an ADR and adds a small client and `netpeer`'s TCP endpoint; new notes on state machines that return messages, malformed cases with exactly one defect, timers on a deadline, mutation runs alone, and long runs)
- M22 — TCP client: complete (commit `b499c62`); `BUILD_SPEC.md` then revised for M22 lessons, and the M23/M24 test servers decided: `netpeer` grows an HTTP server (M23) and a TLS server with repository-owned certificates (M24), ADR 0023 amended. M23 inherits the connection channel API (`OPEN`, `stream`, `nc` as the example), 2 connections and 4 KiB buffers, unmeasured low throughput, no routing, no heap in programs, and the next numbers (syscall 28, error 20, kind 11, protocol operation 8, status 15); M23's HTTP parser is a host-tested user-space library that parses incrementally, and saves go through a temporary file and a rename. New notes on the first endpoint a client sends being `Busy`, large service state as a constant static, channels without a "room again" wake, smoke tests with real programs, and killing a hung mutant's process group.
