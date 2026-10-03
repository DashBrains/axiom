# Axiom status

## Current milestone
M19 — VirtIO network device, bounded packet buffers, and frames for a user-space service: complete

## Verified
- **Prerequisites** (on `ef889ec`): `docs/status.md` recorded M18 complete (commit `fe1d04c`), with `services` and `service` passing on macOS and in the Ubuntu 24.04 container. The networking roadmap was reconfirmed as the post-M17 revision left it: the driver in the kernel, the stack from Ethernet up as a user-space service (M20–M22), and this milestone handing it frames.
- **Acceptance — `tools/test-serial.sh net`:** pass (33), 28 checks from ring 3 through syscall proxies holding delegated `NetDevice` handles, against `netpeer` on QEMU's `dgram` netdev (ADR 0023).
  - **Boot:** `Axiom: net: virtio-net at 00:03.0, mac 52:54:00:12:34:56, 0 sent, 0 received, 0 dropped, 0 malformed`.
  - **Frames:**
    - `net_info` reports the harness's MAC;
    - a short (60-byte), a minimum (14-byte, header only), and a full-size (1,514-byte) frame each come back from the peer exactly (addresses swapped, `E` marked `e`).
  - **Refusals:**
    - nothing waiting reads as 0;
    - frames of 13 and 1,515 bytes, and a frame outside the user window (`InvalidArgument`);
    - a directory handle (`WrongKind`);
    - the delegated handle has no `DUPLICATE` (`AccessDenied`);
    - `net_send` without `WRITE`, and `net_receive`, `net_info`, and `wait_any` without `READ` (`AccessDenied`);
    - a frame larger than the reader's 20-byte buffer is `InvalidArgument` and stays, then reads whole.
  - **Waiting:**
    - `wait_any` returns the device (index 1) beside a channel, and the channel (index 0) when it is the one ready;
    - with nothing ready, a 3-tick wait is `TimedOut`;
    - a thread blocked in `wait_any(FOREVER)` on the device wakes and reads the echo of a frame another process sent.
  - **Backpressure:** a burst of 40 64-byte frames left unread fills exactly the 16 receive buffers and stays at 16 for 20 more ticks; then all 40 arrive, in order, and nothing was dropped (QEMU held the rest).
  - **Faults:** an injected malformed completion fails the device: receive and send are `Io`, `info` shows `failed` and 1 malformed. After `reinitialize`, an echo flows again.
  - **Afterwards:** every count is back at its baseline.
  - **The peer's side** (its log, checked by the harness): `burst 19 -> 40 frames`, `quit`, and no `other` frames (no firmware or stray traffic): `netpeer: 9 frames in, 47 out, 0 other`.
- **The block cases on the shared core:** `block`, `fat`, `disk`, `fat-write`, `persist`, and `editor` pass unchanged on the refactored `virtio-blk`.
- `cargo test --workspace --exclude kernel` — pass, 250 host tests (230 before):
  - `virtio-core` 6 new: out-of-order completion, a full queue, every malformed completion (index, id, length, a chain completed twice), forged completions, index wrap-around with descriptor reuse, size bounds;
  - `virtio-net` 10 new, against a simulated device: negotiation and posting, exact round trips, size checks, transmit exhaustion, receive exhaustion with the device holding frames, every bad-metadata case, an unset buffer count, ring violations and recovery, injected faults, a device without a MAC;
  - `virtio-blk` 12, unchanged;
  - `netpeer` 3 new (echo, burst, quit and other traffic);
  - `abi` 1 new (the `net::Info` record), with the frozen numbers covering syscalls 24–26 and kind 10.
- **Mutation checks** (each applied by script, which asserts that its replacement matched, then reverted; the tests pass again):
  - `virtio-core`: the used index allowed past the chains in flight, or the used length not checked → `malformed_completions_are_refused` (and `virtio-blk`'s and `virtio-net`'s ring-violation tests);
  - `virtio-net`:
    - the GSO field ignored → `bad_metadata_drops_the_frame_and_keeps_the_buffer`;
    - a violation leaving the device ready → `ring_violations_reset_the_device_until_reinitialized`, and in QEMU `the device counts the violation`;
    - a dropped frame's buffer not re-posted → `bad_metadata_drops_the_frame_and_keeps_the_buffer`;
      - **Gap found and closed:** this was not caught at first. The test read the 16 frames one by one, and each read returned a buffer, so the device filled the lost buffer's place. It now polls first and requires all 16 buffers to hold frames at once.
  - the kernel:
    - `wait_any` not re-polling the device each tick → `net` times out (the waiter never wakes);
    - `net_receive` not requiring `READ` → `net_receive needs READ`.
- **Final runs:**
  - `cargo clean`, then `tools/ci.sh all` — exit 0: layout ok, fmt, metadata, 30 clippy runs (the workspace plus all 29 kernel test features), 250 host tests, the release image, and 32/32 QEMU cases (`net` new).
  - `tools/test-serial.sh --release` — 32/32.
  - **Ubuntu 24.04 container matching the CI runner** (QEMU 8.2.2, Ubuntu OVMF; source copied without `target/`): `tools/ci.sh all` exit 0 — layout ok, 30 clippy runs, 250 host tests, 32/32 QEMU cases, `net` included (`dgram` works there as on QEMU 11.1). The boot archive (14 programs) is byte-identical on both hosts and unchanged from M18 (no user program changed): SHA-256 `9b520f27…c86d06`.
- **Interactive smoke test:**
  `tools/run-qemu.sh` (normal image) with the test NIC (`-- -netdev dgram,… -device virtio-net-pci,…`) and `netpeer` started by hand, driven through stdin:
  - boot prints `Axiom: net: virtio-net at 00:03.0, mac 52:54:00:12:34:56, 0 sent, 0 received, 0 dropped, 0 malformed`, then `Axiom: services: wcd started`;
  - `devices` shows the NIC beside the block device;
  - `objects` shows the kernel's handle: `7/64 handles in use (… directory 1, net device 1); 10 objects live`;
  - `mem` shows 594 frames in use (M18's 576 plus the 18 DMA pages);
  - in `usermode sh`, `write /notes.txt alpha beta` then `wc /notes.txt` gives `1 2 11`, and `wc /disk/README.TXT` gives `1 8 45`; then `exit`;
  - `objects` and the 594 frames are unchanged, the NIC still shows 0 frames each way, and `reboot`.

  No panic. The peer received nothing during the boot (no firmware network traffic).
- **Reviewed against `docs/ARCHITECTURE.md`:**
  - **§9 and §11:** the network driver is kernel-resident like the block driver, behind a polled API, and reaches user space only through a typed, rights-checked handle; nothing in an interrupt handler touches it.
  - **§13:** `drivers/virtio/` and `tools/netpeer/` are documented and enforced by the layout check.
  - Nothing above raw frames exists: no IP, sockets, or service yet.

## Changed
- `drivers/virtio/core/` — new (`virtio-core`): the modern PCI transport, a split virtqueue with several chains in flight and validated completions, DMA accessors; host tests.
- `drivers/storage/virtio-blk/` — runs on `virtio-core`; behavior and tests unchanged.
- `drivers/network/virtio-net/` — new: the network driver core (fixed buffer pools, frame validation, failure and re-initialization, fault injection for tests); host tests against a simulated device.
- `kernel/src/devices/virtio.rs` — new: the VirtIO glue both drivers share (capability walk, MMIO regions, DMA pages), moved out of `block.rs`.
- `kernel/src/devices/block.rs` — uses it.
- `kernel/src/devices/net.rs` — new: binding, polling, `send`/`receive`/`ready`, and test hooks.
- `kernel/src/devices/mod.rs` — probes the NIC.
- `kernel/src/boot/mod.rs` — creates the `NetDevice` object when a NIC is bound.
- `kernel/src/objects/mod.rs` — `Object::NetDevice` and the kernel's handle to it.
- `kernel/src/syscall/net.rs` — new: `net_send`, `net_receive`, `net_info`.
- `kernel/src/syscall/mod.rs` — their dispatch.
- `kernel/src/syscall/ipc.rs` — `wait_any` accepts the device and polls it at least every tick.
- `kernel/src/console/shell.rs` — `devices` shows the NIC; `objects` counts `net device` handles.
- `kernel/src/tests/net.rs` — new: the `net` case.
- `kernel/src/tests/mod.rs`, `tests/proxy.rs` — registration; proxy calls for the new syscalls.
- `kernel/Cargo.toml` — the two driver crates; `test-net`.
- `protocols/kernel-abi/src/lib.rs` — `ObjectKind::NetDevice` (10), syscalls 24–26, `abi::net`; tests.
- `runtime/native/src/lib.rs` — `net_send`, `net_receive`, `net_info`.
- `tools/netpeer/` — new: the host-side test peer.
- `tools/test-serial.sh` — the `net` case, with the peer and the NIC; the `objects` line in `shell`, `userland`, and `service`.
- `tools/check-layout.sh`, `docs/ARCHITECTURE.md` §13 — `drivers/virtio` and `tools/netpeer`.
- `Cargo.toml`, `Cargo.lock` — the three new members.
- `docs/adr/0022-virtio-net-and-the-frame-handle.md`, `docs/adr/0023-test-network-topology.md` — new.
- `docs/invariants.md` — D6 new; D2–D4, X6, and A6 updated.
- `README.md` — the `net` case, `devices`, and the layout.
- `docs/status.md` — this ledger.

## Decisions
Recorded in [ADR 0022](adr/0022-virtio-net-and-the-frame-handle.md) and [ADR 0023](adr/0023-test-network-topology.md):
- **A shared VirtIO core** (`drivers/virtio/core`, a new `drivers/` area) with a multi-chain split virtqueue that validates every completion against driver-held state; `virtio-blk` moved onto it.
- **Fixed buffer pools:** 16 receive and 16 transmit buffers of 2 KiB, 18 DMA pages (28 of 256 with the block driver). One descriptor per frame, no offloads or mergeable buffers; `num_buffers` 0 or 1 is accepted (QEMU leaves it 0).
- **Polling on use:** each send, receive, and readiness check polls; a thread waiting on the device wakes every tick (`POLL_TICKS`). No kernel poller task, nothing in interrupt context.
- **Backpressure:** unread frames hold receive buffers and are never overwritten; the device holds or drops what does not fit; a full transmit pool is `Busy`.
- **The frame handle:** a `NetDevice` object (kind 10) created at boot, held only by the kernel, handed out by delegation. Syscalls `net_send` (24), `net_receive` (25), `net_info` (26); `wait_any` accepts it with `READ`. Two copies per frame. M20 starts the network service as a boot service holding it.
- **Test network:** QEMU's `dgram` netdev to `tools/netpeer` over loopback UDP (ports 47201/47202), no root, no host network; the plan for M20–M24's peers is in ADR 0023.
- **Dependencies:** no external crates. New workspace crates: `virtio-core`, `virtio-net`, and `netpeer` (host tool, `std` only).

## Known limitations
- **One NIC, polled:** frames are noticed within a tick of a wait, and a waiter on the device is switched in every tick.
- **Fixed pools** of 16 + 16 buffers; no offloads, VLANs, multiqueue, or mergeable buffers.
- **Two copies per frame;** no shared memory.
- **Oversized frames from the wire are not tested in QEMU:** without mergeable buffers QEMU queues a frame that fits no buffer rather than delivering it. The driver's checks are host-tested.
- **No holder yet:** only test kernels delegate the handle; `usermode` and `sh` do not pass it, and no service exists until M20.
- **Shared ports:** two `net` runs at once in one network namespace would contend for UDP 47201/47202.
- **Not yet a microkernel:** the VFS, FAT32, and both drivers are in the kernel.
- **GitHub CI:** hasn't run M19 yet (not pushed).

## Next milestone
M20 — Ethernet, ARP, IPv4, and ICMP, as specified in `docs/BUILD_SPEC.md`; not started.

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
