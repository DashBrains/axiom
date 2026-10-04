# Axiom status

## Current milestone
M21 — UDP, DHCP, and DNS: complete

## Verified
- **Prerequisites** (on `37d2132`): `docs/status.md` recorded M20 complete (commit `411a303`), with `netd` and `ping` passing on macOS and in the Ubuntu 24.04 container (firmware frames classified by `netpeer`). The post-M20 revision listed what M21 inherits: a static address, no broadcast, the one-request model, 256-byte messages, and `netpeer` rejecting UDP.
- **Acceptance — `tools/test-serial.sh dns`:** pass (33), 21 checks, driven from ring 3 through a syscall proxy speaking the protocol. The peer runs with a 20 s lease.
  - **DHCP:**
    - one exchange (1 discover, offer, request, ack) gives state `Bound`, `10.0.2.15/24`, router, DNS, and DHCP server `10.0.2.2`, and a 20 s lease;
    - a ping to the peer at that address is answered;
    - at T1 (10 s) the lease is renewed by unicast (`dhcp request 10.0.2.15 (renewing) -> ack` in the peer's log), and the address is kept with more than 10 s left.
  - **Lookups:**
    - `peer.axiom.test` resolves to `10.0.2.2` with TTL 60, and `Peer.AXIOM.test` then comes from the cache;
    - `alias.axiom.test` follows its CNAME to `10.0.2.2`;
    - `mismatch.axiom.test` first gets a response with another ID, which is ignored, and then the right one (`10.0.2.40`);
    - `short.axiom.test` (TTL 1) is cached, then asked for again after 150 ticks.
  - **Refusals:**
    - `nope` is `NotFound`, `empty` is `NoAddress`, and `servfail` is `ServerFailure`;
    - `truncated`, `oversized` (678 bytes), and `cyclic` (a compression pointer to itself) are `BadResponse` with their problem;
    - `silent` times out (`TimedOut`) after at least 300 ticks and three sends;
    - `a..b`, `under_score.test`, `-dash.test`, and an empty name are refused (`BadRequest`) with no query.
  - **Clients:** while one client's lookup waits on the silent server, another process's client resolves `alias.axiom.test` from the cache; the first then times out on its own (after two sends in 200 ticks).
  - **Counters, exact:** 16 queries, 5 answers, 3 cache hits, and 1 each of mismatched, truncated, oversized, malformed, not found, server failure, and no address.
  - **Afterwards:** stopping the service closes its clients' channels, and every count is back at its baseline.
  - **The peer's log:** one discover, one selecting and one renewing request, every query with its outcome (16 in all, five for `silent`), and nothing bad.
- **`tools/test-serial.sh ping`** (interactive, the kernel shell image with the NIC and peer): pass (0).
  - the M20 steps, at the address DHCP gave;
  - `net` prints `address 10.0.2.15/24 (DHCP Bound, lease 3600 s, … s left)`, the servers, the device, the drop and DHCP and DNS counters, and the ARP cache;
  - `host peer.axiom.test` twice prints `… has address 10.0.2.2 (ttl 60 s)`, then `(cached, ttl … s)`;
  - `host nope.axiom.test` is `not found`, and `host bad..name` is `not a valid name` (exit 1 each);
  - `objects` is identical before and after;
  - the peer's log shows the DHCP exchange and the two queries.
- **`netd` (M20's case):** passes, after waiting for DHCP. Its first status now shows 2 frames sent (the DHCP broadcasts). Its malformed set's "unsupported protocol" frame is now TCP, since UDP is parsed.
- **The other cases** are unchanged.
- `cargo test --workspace --exclude kernel` — pass, 295 host tests (271 before):
  - `net-stack` 30 (19 new):
    - UDP (checksums computed independently, zero checksums, lengths, unbound ports);
    - the unconfigured interface (only UDP broadcasts; broadcasts sent from `0.0.0.0`) and reconfiguration;
    - DHCP (the exchange, backoff and restart, 18 refused replies, NAKs, renewal by unicast, rebinding by broadcast, expiry);
    - DNS (exact queries, name rules, compression, case, CNAMEs, TTLs, 26 refused responses, the cache, matching, retries, deadlines, ports, and 50,000 damaged responses);
  - `net-protocol` 7 (2 new): `CONFIG`, `RESOLVE`, and their replies, with every refusal;
  - `netpeer` 11 (3 new): the guest's own DHCP client and DNS parser (`net-stack`) run against the servers. They get and renew a lease, and each name gets its expected answer or refusal.
- **Mutation checks** (each applied by script, which asserts that its replacement matched, then reverted; the tests pass again):
  - **`net-stack`:**
    - the UDP checksum ignored → `configured_udp_is_checked_and_delivered`;
    - an unconfigured interface taking unicast → `an_unconfigured_interface_takes_only_udp_broadcasts`;
    - a broadcast reaching ICMP → `configured_udp_is_checked_and_delivered`.
  - **DHCP:**
    - the transaction ID ignored, repeated options allowed, or non-contiguous masks allowed → `replies_that_are_not_ours_are_ignored`;
    - renewal by broadcast instead of unicast → `leases_are_renewed_then_rebound_then_given_up`.
    - **Gap found and closed:** the mask mutation was not caught at first. The test's "gap in the mask" case added a second mask option, so it was refused as a repeated option, never for the gap. It now replaces the mask.
  - **DNS:**
    - the ID, the question, the truncation flag, or the size limit ignored → `bad_responses_are_refused_by_reason` (and the resolver tests);
    - responses from any sender accepted → `mismatched_responses_are_ignored_and_the_real_one_taken`;
    - the cache ignoring TTLs → `the_cache_keeps_answers_for_their_ttl`;
    - compression pointers allowed to loop → the tests hang, killed by a 300 s alarm.
  - **`netd`:** lookup ports never unbound → `dns` fails (lookups after the 7th are `Busy`).
  - **A process error, not a defect:** I first ran the container's network rounds while the mutation script was editing the tree. Its copy was built with the compression-loop mutant, and `dns` hung there on `cyclic.axiom.test` (`netd` spinning). From a fresh copy and an empty `target/`, `netd` is byte-identical to the macOS build, and `dns`, `netd`, and `ping` pass in the container (2 rounds each). A run killed mid-mutation had also left `dns.rs` mutated; it was restored, and the tree checked for leftover mutations.
- **Final runs:**
  - `cargo clean`, then `tools/ci.sh all` — exit 0: layout ok, fmt, metadata, 32 clippy runs (the workspace plus all 31 kernel test features), 295 host tests, the release image, and 35/35 QEMU cases (`dns` new).
  - `tools/test-serial.sh --release` — 35/35.
  - **Ubuntu 24.04 container matching the CI runner** (QEMU 8.2.2, Ubuntu OVMF; a fresh copy without `target/`): `tools/ci.sh all` exit 0 — layout ok, 32 clippy runs, 295 host tests, 35/35 QEMU cases. The firmware's IPv6 frames appeared before the guest in 4 network logs, and were classified as such.
  - **Boot archive:** byte-identical on both hosts (18 programs): SHA-256 `85308802…a8521c`.
- **Interactive smoke test:**
  - **`tools/run-qemu.sh --net`**, driven through stdin:
    - boot starts `wcd` and `netd`; `objects` shows `9/64 … net device 1; 15 objects live`, and `mem` 618 frames in use;
    - in `usermode sh`:
      - `net` shows `address 10.0.2.15/24 (DHCP Bound, lease 3600 s, … s left)`, the servers, and the counters;
      - `host alias.axiom.test` gives `10.0.2.2`;
      - `host cyclic.axiom.test` gives `bad response (malformed)`;
      - `ping 10.0.2.2 2` gets 2 replies;
      - `wc /disk/README.TXT` gives `1 8 45`;
    - after `exit`, `objects` and the 618 frames are unchanged; `reboot`;
    - the peer's log shows the DHCP exchange, the two queries, and the pings, and the peer was stopped when the script ended.
  - **`tools/run-qemu.sh`** (no NIC): only `wcd` starts, and `objects` is unchanged; `reboot`.

  No panic.
- **Reviewed against `docs/ARCHITECTURE.md`:**
  - **§3:** DHCP and DNS run in the user-space network service, and the kernel did not change.
  - **§6:** the protocol's new requests keep the failure semantics (one reply each, cancellation by closing, typed failures).
  - **§13:** the new code is in documented areas (`system/networking/stack`, `system/utilities/{net,host}`); no layout change.

## Changed
- `system/networking/stack/src/udp.rs` — new: UDP.
- `system/networking/stack/src/dhcp.rs`, `dhcp/tests.rs` — new: the DHCP client.
- `system/networking/stack/src/dns.rs`, `dns/tests.rs` — new: the DNS client, cache, and resolver.
- `system/networking/stack/src/lib.rs`, `ipv4.rs`, `tests.rs` — the unconfigured interface, configuration changes, broadcast, UDP ports, `send_udp`, `SendError` (was `PingError`), `checksum_of`; tests (M20's "UDP is unsupported" case is now TCP).
- `protocols/network/src/lib.rs`, `tests.rs` — `CONFIG`, `RESOLVE`, statuses 8–12, `Problem`, `DhcpState`, the DHCP and DNS counters; `MAX_NAME` 250.
- `system/networking/netd/src/main.rs` — DHCP and DNS in the service; its state in a `Static`.
- `runtime/native/src/lib.rs` — `Static<T>`.
- `system/utilities/net/`, `system/utilities/host/` — new programs.
- `system/utilities/ping/src/main.rs` — `NotConfigured`.
- `tools/netpeer/src/services.rs` — new: the DHCP and DNS servers; tests.
- `tools/netpeer/src/ip.rs`, `main.rs`, `Cargo.toml` — UDP dispatch, `--lease`, the malformed set's TCP frame; `net-stack` as a dev-dependency.
- `kernel/src/tests/dns.rs` — new: the `dns` case.
- `kernel/src/tests/netclient.rs` — new: the protocol client shared by `netd` and `dns`.
- `kernel/src/tests/netd.rs` — uses it; waits for DHCP.
- `kernel/src/tests/mod.rs`, `tests/proxy.rs`, `kernel/Cargo.toml` — `test-dns`.
- `tools/test-serial.sh` — the `dns` case; `net` and `host` in `ping`; the peer's lease per case.
- `tools/build-image.sh` — ships `net` and `host`.
- `Cargo.toml`, `Cargo.lock` — the two new members.
- `docs/adr/0025-udp-dhcp-and-dns.md` — new.
- `docs/adr/0023-test-network-topology.md` — M21's servers done.
- `docs/invariants.md` — N1–N3 extended, N4 new.
- `README.md` — `net`, `host`, DHCP and DNS, the cases, and the layout.
- `docs/status.md` — this ledger.

## Decisions
All recorded in [ADR 0025](adr/0025-udp-dhcp-and-dns.md):
- **Placement:** UDP, DHCP, and DNS are host-tested modules of `net-stack` that only return messages; `netd` sends them. No kernel change.
- **Clients do not get UDP** in this milestone; only DHCP and DNS use it. Datagrams go only to bound ports (8 slots), and the service consumes each as it arrives, so no receive queue is needed.
- **Broadcast:** only UDP to `255.255.255.255`. An unconfigured interface takes nothing else, sends from `0.0.0.0`, and answers nothing.
- **DHCP:**
  - RFC 2131's states, with retransmission bounds;
  - strict reply validation;
  - unicast renewal at T1, broadcast rebinding at T2, and the address given up at expiry or on a NAK;
  - no DECLINE, conflict detection, INFORM, RELEASE, or relays.
- **DNS:**
  - A records only;
  - random IDs and ports;
  - mismatched responses ignored;
  - backward-only compression pointers;
  - 512-byte responses, and no TCP fallback;
  - CNAME chains of at most 8;
  - an 8-entry TTL cache.
- **The protocol stays version 1:** additive `CONFIG`, `RESOLVE`, and statuses 8–12.
- **Dependencies:** no external crates. New workspace crates: `user-net` and `user-host`. `netpeer` has a dev-dependency on `net-stack`.

## Known limitations
- **DNS servers must be on the local network.** The router from DHCP is recorded but unused (no routing).
- **A records only;** no TCP fallback for truncated answers; names up to 250 bytes; 8 cache entries.
- **No client-facing UDP.**
- **Predictable IDs and ports:** transaction IDs and ports come from a seed of the MAC and the start time. That is acceptable on the hermetic test network, and is not a claim of spoofing resistance.
- **Rebinding, expiry, and NAKs** are tested on the host only. In QEMU only the renewal is exercised (a 20 s lease).
- **Every earlier limitation stands:** one interface, no fragments, 6 clients, polling, and a failed device staying failed.
- **GitHub CI:** hasn't run M21 yet (not pushed).

## Next milestone
M22 — TCP client, as specified in `docs/BUILD_SPEC.md`; not started.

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
