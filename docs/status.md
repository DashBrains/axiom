# Axiom status

## Current milestone
M20 — the network service: Ethernet, ARP, IPv4, and ICMP (`ping`): complete

## Verified
- **Prerequisites** (on `2afbc7b`): `docs/status.md` recorded M19 complete (commit `aa71e47`), with `net` passing on macOS and in the Ubuntu 24.04 container. A user program holding the `NetDevice` handle exchanged raw frames with `netpeer`, and the post-M19 revision listed what M20 inherits (a kernel-held handle, non-blocking frame syscalls, per-tick polling, no recovery outside test kernels).
- **Acceptance — `tools/test-serial.sh netd`:** pass (33), 29 checks. The test starts `netd` as a boot service holding the device and drives it from ring 3 through syscall proxies speaking its protocol, against `netpeer` (`10.0.2.2`).
  - **Status:** the device's MAC, `10.0.2.15/24`, the device working, an empty ARP cache, nothing sent.
  - **ARP and ICMP:**
    - a ping to the peer is answered (32 bytes, TTL 64, data matched) after one ARP request, and the cache then holds `10.0.2.2` at `02:00:00:00:00:01`;
    - a second ping sends no ARP request;
    - `10.0.2.3` (silent) is `Unreachable` after exactly 3 ARP requests, and its entry shows failed;
    - `10.0.3.1`, `8.8.8.8`, our own address, and the broadcast address are `NoRoute`, and nothing is sent;
    - an echo the peer ignores (`axiom:silent`) is `TimedOut`.
  - **Malformed frames:**
    - on `axiom:malformed`, the peer sends 14 frames ahead of the reply: IPv6, another MAC, 10 bytes of IPv4, version 6, header length 16, a bad header checksum, a total length beyond the frame, two fragments, a bad ICMP checksum, 4 bytes of ICMP, an ARP hardware length of 8, another IPv4 destination, and UDP;
    - the counters rise by exactly not-for-us 2, unsupported 2, truncated 2, malformed 3, checksum 2, length 1, and fragment 2;
    - no echo or ARP reply is sent for any of them (and the peer logs no reply to one), and 15 frames were received.
  - **The peer's requests:** on `axiom:ping-me`, the peer's ARP request for `10.0.2.15` and its echo request (padded to 60 bytes) are answered and counted.
  - **The protocol:**
    - another version is refused `Unsupported`, and a short ping, a ping with 193 data bytes, an unknown operation, and an empty message `BadRequest`;
    - a request carrying a handle is refused, and the handle is closed (its peer sees `PeerClosed`);
    - the client is still served after each refusal.
  - **Clients:**
    - while one client's ping waits for ARP, another process's client is answered;
    - with 6 clients connected, the 7th connection is refused (`PeerClosed`);
    - a client that leaves with a ping in progress is dropped, freeing its place;
    - a client that does not read is disconnected after 4 replies;
    - the first client is still served.
  - **The device:**
    - an injected malformed completion fails the device: pings get `DeviceFailed`, and the status shows it;
    - the failed device does not keep the service busy: at most 2 switch-ins in 20 ticks, against at least 10 while it polls a working device;
    - after `net::reinitialize`, the service's probe finds the device working, and pings are answered again.
  - **Afterwards:**
    - the peer is told to quit;
    - stopping the service closes its clients' channels (`PeerClosed`);
    - every count is back at its baseline.
  - **The peer's log** (checked by the harness):
    - one ARP request for `10.0.2.2` (replied), and three each for `.3`, `.4`, and `.5` (no answer);
    - `malformed: 14 frames`, the `ping-me` exchange (`arp reply: 10.0.2.15 is at 52:54:00:12:34:56`, `icmp echo reply from 10.0.2.15 seq 1 len 13: ok`), the silent echo, and `quit`;
    - no `bad`, `unexpected`, or `other` line.
- **Acceptance — `tools/test-serial.sh ping`:** pass (0; interactive, the kernel shell image with the NIC and `netpeer`).
  - **Boot:** `Axiom: services: wcd started`, then `Axiom: services: netd started`.
  - **In `usermode sh`:**
    - `ping 10.0.2.2` prints `PING 10.0.2.2: 32 data bytes`, three `32 bytes from 10.0.2.2: seq N, ttl 64, time T ms`, and `--- 10.0.2.2: 3 sent, 3 received`;
    - `ping 10.0.2.3 1` prints `10.0.2.3: seq 1: unreachable (no ARP reply)` and exits 1;
    - `ping 10.0.3.1` prints `ping: 10.0.3.1: no route (not on the local network)`;
    - `ping nowhere` and `ping 10.0.2.2 11` print the usage and exit 2.
  - **`objects`** is identical before and after: `9/64 handles in use (… channel 2, process 2, … net device 1); 15 objects live`.
  - **The peer's log:** one ARP request for `.2`, three echo requests of 32 bytes, three ARP requests for `.3`, and nothing bad.
- **Firmware traffic (found in the Ubuntu container):**
  - the first container run failed `ping` on one foreign frame in the peer's log. With the frame's type and sender logged, 3 of 5 rounds of `ping`/`netd` showed 1–2 IPv6 frames (86 and 78 bytes, EtherType 86dd) from the NIC's MAC, always before the guest's first frame. This is Ubuntu's OVMF, whose built-in VirtIO network driver starts its IPv6 stack;
  - OVMF's fw_cfg switches that turn off PXE did not stop them (5 more rounds: the frames still appeared), so they were not kept;
  - the kernel resets the device before it sends anything, and the link keeps order, so `netpeer` now logs foreign frames before the guest's first as `before the guest: …` (ADR 0023, amended). Afterwards, 5 rounds of `ping`, `netd`, and `net` passed (15/15), with three firmware frames classified that way;
  - QEMU 11.1's firmware on macOS never sent any.
- **The existing cases:** images without a NIC start only `wcd`, so `shell`, `userland`, and `service` are unchanged. `net` passes with the extended `netpeer` (its M19 frames behave as before), and `services` passes with the service table.
- `cargo test --workspace --exclude kernel` — pass, 271 host tests (250 before):
  - `net-stack` 11 new: checksum vectors (RFC 1071 and a real header); ARP answers, resolution, coalescing, retries, failure and its expiry, eviction of the least recently used, refreshes, and unsolicited messages ignored; exact echo replies, with link padding and at full size; 28 malformed frames, each dropped for its one defect with nothing sent or learned; no-route addresses; refused sends counted; 20,000 randomly damaged frames;
  - `net-protocol` 5 new: every message round-trips, malformed requests are refused, and address text parses strictly;
  - `netpeer` 8 (5 new): ARP answered for `10.0.2.2` only, echo requests checked and answered, the commands' frames sent before the reply, each malformed frame differing from a valid one, and foreign frames before the guest's first logged as the firmware's;
  - `abi` 19: the frozen numbers cover syscall 27, and the slot constants are ordered.
- **Mutation checks** (each applied by script, which asserts that its replacement matched, then reverted; the tests pass again):
  - **`net-stack`:**
    - the IPv4 header checksum, the total-length bound, the fragment check, the ICMP checksum, or the source check removed → `malformed_frames_are_dropped_by_reason`;
    - ARP lookups not coalesced → `a_ping_resolves_its_address_once_then_goes_out` and the retry test;
    - entries with waiters evictable → `the_cache_is_bounded_and_evicts_the_least_recently_used`;
    - unsolicited replies, or requests between other hosts, creating entries → `unsolicited_arp_teaches_nothing_new_but_refreshes`.
  - **`netd`:**
    - a failed device left in the wait set → `netd` fails: the service spins on the always-ready device and stops answering pings (`ping: TimedOut` at the failure check);
    - requests carrying handles served → `a request carrying a handle is refused, and the handle closed`;
    - clients that do not read kept → `netd` times out (the client is never disconnected).
  - **The loader** not granting slot 3 → `ping` fails (`ping: no network service`).
- **Final runs:**
  - `cargo clean`, then `tools/ci.sh all` — exit 0: layout ok, fmt, metadata, 31 clippy runs (the workspace plus all 30 kernel test features), 271 host tests, the release image, and 34/34 QEMU cases (`netd` and `ping` new).
  - `tools/test-serial.sh --release` — 34/34.
  - **Ubuntu 24.04 container matching the CI runner** (QEMU 8.2.2, Ubuntu OVMF; source copied without `target/`): `tools/ci.sh all` exit 0 — layout ok, 31 clippy runs, 271 host tests, 34/34 QEMU cases. The firmware's IPv6 frames appeared in that run's `net` and `ping` logs, classified as `before the guest`.
  - **Boot archive:** byte-identical on both hosts (16 programs): SHA-256 `21e92be0…6229a4`.
- **Interactive smoke test:**
  - **`tools/run-qemu.sh --net`** (normal image, with the NIC and `netpeer`), driven through stdin:
    - boot prints the NIC, `Axiom: services: wcd started`, and `Axiom: services: netd started`;
    - `objects` shows `9/64 handles … net device 1; 15 objects live`, and `mem` shows 611 frames in use and 20 user pages in 2 address spaces;
    - in `usermode sh`:
      - `ping 10.0.2.2 2` gets 2 replies;
      - `ping 10.0.2.9 1` is unreachable after 3 ARP requests (in the peer's log);
      - `write /notes.txt alpha beta` then `wc /notes.txt` gives `1 2 11` through `wcd`;
    - after `exit`, `objects` and the 611 frames are unchanged; `reboot`;
    - the peer was stopped when the script ended.
  - **`tools/run-qemu.sh`** (no NIC): only `wcd` starts, and `objects` is M19's `6/64 … net device 0; 9 objects live`; `reboot`.

  No panic.
- **Reviewed against `docs/ARCHITECTURE.md`:**
  - **§2–§3:** the network stack runs as an isolated user-space service, as §3 intends for networking. The kernel's network exposure is still raw frames, and the kernel never parses an IP header.
  - **§6:** the service protocol is versioned and specifies limits, backpressure, cancellation, and peer death.
  - **§12:** boot services remain started by the kernel shell, with no supervisor or restart policy.
  - **§13:** the new code is in documented areas (`system/networking/`, `protocols/network/`, `system/utilities/`); no layout change.

## Changed
- `protocols/network/` — new (`net-protocol`): the service protocol, version 1; host tests.
- `system/networking/stack/` — new (`net-stack`): Ethernet II, ARP, IPv4, and ICMP echo; host tests.
- `system/networking/netd/` — new (`user-netd`): the network service.
- `system/utilities/ping/` — new (`user-ping`): the client.
- `protocols/kernel-abi/src/lib.rs` — `TICKS` (27), `NETWORK_SLOT` (3); tests.
- `runtime/native/src/lib.rs` — `ticks`.
- `kernel/src/syscall/mod.rs` — dispatches `ticks`.
- `kernel/src/process/services.rs` — boot services as a table (`Service`); `netd` with the device grant, only with a NIC.
- `kernel/src/process/loader.rs` — grants slot 3 after slot 2.
- `kernel/src/console/shell.rs` — starts every available service; `reap` covers them all.
- `kernel/src/devices/net.rs` — the test hooks also for `test-netd`.
- `kernel/src/tests/netd.rs` — new: the `netd` case.
- `kernel/src/tests/mod.rs`, `tests/proxy.rs`, `tests/services.rs` — registration, proxy helpers, the service table.
- `kernel/Cargo.toml` — `test-netd`, with `net-protocol` for it only.
- `system/shell/sh/src/main.rs` — passes slot 3.
- `tools/netpeer/` — the IPv4 side (`src/ip.rs`): ARP, echo, guest-frame checks, commands, malformed frames; firmware frames before the guest's first; `other` lines name the EtherType and sender; tests.
- `tools/qemu-env.sh` — `prepare_network_args`, the NIC and link shared by the harness and `run-qemu.sh`.
- `tools/test-serial.sh` — the `netd` and `ping` cases; the NIC and peer for every session that needs them; peer-log checks shared with `net`.
- `tools/run-qemu.sh` — `--net`.
- `tools/build-image.sh` — ships `netd` and `ping`.
- `Cargo.toml`, `Cargo.lock` — the four new members.
- `docs/adr/0024-the-network-service.md` — new.
- `docs/adr/0023-test-network-topology.md` — amended: firmware frames before the guest's first.
- `docs/invariants.md` — N1–N3 new; X7 and D6 updated.
- `README.md` — `ping`, the network service, `--net`, the cases, and the layout.
- `docs/status.md` — this ledger.

## Decisions
All recorded in [ADR 0024](adr/0024-the-network-service.md):
- **Placement:**
  - the stack is a host-tested `no_std` library (`system/networking/stack`), run by the `netd` service;
  - the client protocol is a contract crate (`protocols/network`);
  - the kernel only hands `netd` the device.
- **Reaching the service: a second grant slot** (`NETWORK_SLOT` 3, after slot 2), not a broker. Each service is reached by its own capability. Revisit when a third service appears or grant slots run out.
- **Boot services are a table.** `netd` starts only with a NIC, holding the device with `READ` and `WRITE` (no `DUPLICATE`).
- **The protocol:**
  - one request at a time per client, and exactly one reply each;
  - `STATUS` and `PING`;
  - typed statuses;
  - refusals that keep the client;
  - cancellation by closing the channel;
  - disconnection of clients that do not read;
  - 6 clients.
- **The stack:**
  - strict validation in a fixed order, drops counted by 7 reasons;
  - ARP with 8 entries, coalescing, 3 retries, negative caching for 1 s, and LRU eviction that spares entries with waiters, learning only from requests for us;
  - no fragments, routing, loopback, or broadcast IPv4;
  - static `10.0.2.15/24`.
- **Time:** `ticks` (syscall 27) lets programs keep their own deadlines; kernel timeouts stay relative.
- **A failed device:** reported (`DeviceFailed`), left out of the wait set and probed every second. Nothing resets it outside test kernels; recovery policy waits for a supervisor.
- **Dependencies:** no external crates. New workspace crates: `net-protocol`, `net-stack`, `user-netd`, and `user-ping`.

## Known limitations
- **One interface, static address,** no routing, loopback, IPv4 broadcast, or fragments; M21 brings DHCP.
- **Small, fixed limits:** 8 ARP entries, 6 clients, one request per client, 192 bytes of ping data.
- **A failed device stays failed** in normal images until reboot.
- **Polling cost:** the idle service is switched in every tick while it waits on the device (M19's polling); there are no device interrupts.
- **Time resolution:** ticks are 10 ms, so `ping` times are whole ticks (often 0 or 10 ms).
- **Grant slots:** slot 3 is the last of 4. A program started by `sh` has no free slot, and the network slot needs the services slot before it.
- **Not yet a microkernel:** the VFS, FAT32, and both drivers are still in the kernel.
- **GitHub CI:** hasn't run M20 yet (not pushed).

## Next milestone
M21 — UDP, DHCP, and DNS, as specified in `docs/BUILD_SPEC.md`; not started.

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
