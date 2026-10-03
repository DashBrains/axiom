# Axiom status

## Current milestone
M17 — channel IPC and a first user-space service: complete

## Verified
- **Prerequisites** (on `6c99006`): `docs/status.md` recorded M16 complete (commit `875ac3a`), with `edit` and `editor` passing on macOS and in the Ubuntu 24.04 container. The post-M16 revision placed channel IPC before networking.
- **Acceptance — `tools/test-serial.sh ipc`:** pass (33), 49 checks from ring 3 through the syscall proxy.
  - **Basics:**
    - `channel` creates two endpoints;
    - a message reaches the other end, and one comes back;
    - four messages fill a queue, and a fifth is `Busy`;
    - messages come out in order, and an empty message is a message;
    - closing both ends destroys the channel.
  - **Refusals, none of which queue anything** (a sentinel sent afterwards is the first message received):
    - a 257-byte payload, 5 handles, a payload outside the user window, or a receive buffer in the kernel half (`InvalidArgument`);
    - `send` or `receive` on a directory handle (`WrongKind`);
    - `send` without `WRITE`, or `receive` without `READ` (`AccessDenied`);
    - a 100-byte message read into 10 bytes is refused and stays queued.
  - **Transfers:**
    - a file handle (held with `READ` and `DUPLICATE`) is sent with `READ` only;
    - a receiver with no handle slots is refused, and the message stays queued;
    - the received handle reads `hello from the data disk`, but cannot be duplicated (no `DUPLICATE`);
    - rights the sender lacks (`WRITE`) and a handle without `DUPLICATE` are refused (`AccessDenied`), a channel endpoint is refused (`WrongKind`), and an invalid handle is refused (`InvalidHandle`);
    - none of these queues anything;
    - with the receiver's table full, `receive` is `OutOfMemory` and the message stays; once one slot frees, it arrives;
    - no file object is left behind.
  - **Exhaustion:** `channel` with one free handle slot, or with the arena full but one slot, fails (`OutOfMemory`) and creates no endpoint.
  - **Two processes** (each holding one end of a pair the kernel created):
    - a receiver blocked in `receive` gets 0 switch-ins over 10 quiet ticks, until a message from the other process wakes it;
    - the peer's closing wakes a blocked receiver with `PeerClosed`, and a later send is `PeerClosed`;
    - two messages sent before the peer process died are delivered, then `PeerClosed`;
    - a file handle queued in an endpoint keeps the file alive after the sender closed its own handle, until the endpoint is destroyed undelivered (its process dropped).
  - **The service (`/bin/wcd`, spawned by the proxy with one endpoint):**
    - it counts a transferred `notes/todo.txt` (26-byte reply: version 1, status 0, `1 3 13`);
    - a bad request gets status `InvalidArgument`;
    - it exits 0 when its client closes, when the client closes before reading the reply, and when the only client endpoint belonged to a process that faulted (`crash`, exit `Faulted(14)`);
    - killing it (from the kernel) while its client is blocked in `receive` wakes the client with `PeerClosed`.
  - **Afterwards:** every count (channels included) is back at its baseline.
- **Acceptance — `tools/test-serial.sh service`:** pass (0; interactive). Through `sh`:
  - `wc /disk/notes/todo.txt` gives `1 3 13 /disk/notes/todo.txt`, and `wc /disk/big.bin` gives `391 1955 100000 /disk/big.bin`;
  - `wc /disk` gives `IsDirectory`, `wc /disk/nope.txt` gives `NotFound` (exit 1), and `wc` with no argument prints its usage (exit 2);
  - the kernel shell's `objects` line is identical before and after the session (`channel 0, process 0, file 0`).
- `cargo test --workspace --exclude kernel` — pass, 230 host tests: the previous 224, plus `message-queue` 5 (new) and `abi` 1 (channel limits; the frozen-number and error-code tests now cover 20–22 and 18).
  - **`message-queue`:**
    - FIFO order with handles, `front` leaving the message queued, and ring wrap-around;
    - refusals (too large, too many handles, full) changing nothing;
    - `drain` handing back each queued handle once (popped ones are the reader's);
    - a zero-capacity queue;
    - 10,000 random operations against a model.
- **Mutation checks** (each applied by script, which asserts that its replacement matched, then reverted; the tests pass again):
  - transfers without `DUPLICATE` → `ipc` fails at `a handle without DUPLICATE cannot be sent`;
  - endpoints sendable → `a channel endpoint cannot be sent`;
  - a refused receive (full table) still taking the message → `ipc` hangs and times out (the test then waits for a message that is gone);
  - `channel` not undoing the pair when the second handle does not fit → `and creates nothing`;
  - a destroyed endpoint keeping its queued handles → `until its endpoint is destroyed undelivered`;
  - a destroyed endpoint not waking its peer, or the scheduler ignoring channel wakes → `ipc` times out;
  - a blocked receiver woken on every scheduling pass → `a blocked receiver stays off the CPU`;
  - `sh` without `DUPLICATE` → `service` fails (`wc: …: AccessDenied`).
  - **Not caught alone:** `receive` checks `READ` twice (before validating memory, and again under the lock), so dropping either check alone changes nothing. Dropping both makes `ipc` time out (a receive on a write-only handle blocks).
- **The programs:** `user-wc` and `user-wcd` are small (the boot archive now has 14 programs).
- **Final runs:**
  - `cargo clean`, then `tools/ci.sh all` — exit 0: layout ok, fmt, metadata, 28 clippy runs (the workspace plus all 27 kernel test features), 230 host tests, the release image, and 30/30 QEMU cases (`ipc` and `service` new).
  - `tools/test-serial.sh --release` — 30/30.
  - **Ubuntu 24.04 container matching the CI runner** (QEMU 8.2.2, Ubuntu OVMF; source copied without `target/`): `tools/ci.sh all` exit 0 — layout ok, 28 clippy runs, 230 host tests, 30/30 QEMU cases. The boot archive (14 programs) is byte-identical on both hosts: SHA-256 `8d59bbf0…57dbea`.
- **Interactive smoke test:** `tools/run-qemu.sh` (normal image), driven through stdin:
  - `objects` shows `channel 0, process 0`;
  - in `usermode sh`, `wc /disk/README.TXT` gives `1 8 45`, then `write /notes.txt one two three` and `wc /notes.txt` gives `1 3 14` (the service counts a RAM file too), then `exit`;
  - `objects` is identical to before, `mem` shows 563 frames in use (as in M16), and `reboot`.

  No panic.
- **Reviewed against `docs/ARCHITECTURE.md`:**
  - **§6:** channels carry bytes and handles with delegation rights only, with backpressure (`Busy`), peer-death reporting (`PeerClosed`), and an ownership rule for queued handles.
  - **§13:** the mechanism is in `kernel/src/ipc/` (already listed), and its queue in a new host-tested kernel library (`kernel/message-queue`, added to §13 and `tools/check-layout.sh` together).
  - The VFS, FAT32, and the drivers remain kernel-resident, so Axiom is still not described as a microkernel.

## Changed
- `protocols/kernel-abi/src/lib.rs` — syscalls `CHANNEL` (20), `SEND` (21), and `RECEIVE` (22); the error `PeerClosed` (18); the `channel` module (limits, endpoint rights, `split`); tests.
- `kernel/message-queue/` — new library: the bounded message queue, with 5 host tests.
- `kernel/src/ipc/mod.rs` — new: endpoints, pair creation, and finalization (queued handles released, peer woken); a kernel-table pair for tests.
- `kernel/src/syscall/ipc.rs`, `syscall/mod.rs` — the three syscalls and their dispatch.
- `kernel/src/scheduler/mod.rs` — `Block::Message`, per-slot wake flags, and `current_slot`.
- `kernel/src/objects/mod.rs` — `Object::Channel` and its finalization.
- `kernel/src/main.rs`, `kernel/Cargo.toml` — the `ipc` module, the `message-queue` dependency, and `test-ipc`.
- `runtime/native/src/lib.rs` — `channel`, `send`, and `receive`.
- `system/utilities/wcd/` — new program: the counting service.
- `system/utilities/wc/` — new program: its client.
- `system/shell/sh/src/main.rs` — children get `DUPLICATE` too.
- `system/utilities/edit/core/src/file.rs` — `PeerClosed` in the editor's error messages.
- `kernel/src/tests/ipc.rs`, `tests/mod.rs`, `tests/proxy.rs` — the `ipc` case; proxy `post`/`finish` and channel helpers; `Counts` gains channels.
- `kernel/src/process/usermode.rs` — `UserContext::handle` also for `test-ipc`.
- `tools/test-serial.sh` — the `ipc` and `service` cases.
- `tools/build-image.sh` — ships `wc` and `wcd`.
- `tools/check-layout.sh`, `docs/ARCHITECTURE.md` §13 — `kernel/message-queue`.
- `Cargo.toml`, `Cargo.lock` — the new packages.
- `docs/adr/0020-channels-and-first-service.md` — new.
- `docs/adr/0015-user-spawn-and-process-abi.md` — marked amended (`sh` grants `DUPLICATE`).
- `docs/invariants.md` — X1–X4 new; S6 and A6 updated.
- `README.md` — programs, the delegation note, the cases, and the layout.
- `docs/status.md` — this ledger.

## Decisions
All recorded in [ADR 0020](adr/0020-channels-and-first-service.md):
- **Two endpoint objects per channel,** each queueing the messages sent to it. They are linked by generation-checked ids, not references.
- **Limits:** 256 bytes and 4 handles per message, and 4 messages per endpoint. Queues are allocated when the pair is created; `send` and `receive` never allocate.
- **Copy semantics for transfers,** as at `spawn` (`DUPLICATE` plus the rights passed on; send then close for a move).
- **Channel endpoints cannot be sent,** which rules out reference cycles through queues.
- **`send` never blocks** (`Busy`). **`receive` blocks,** delivers what is queued before reporting `PeerClosed`, and leaves a message that does not fit queued.
- **Wakeups** are per-slot atomic flags set under `OBJECTS`, so the scheduler never takes `OBJECTS`.
- **The first service** is `wcd`, reached only through its endpoint, with `wc` as its client.
- **`sh` grants `DUPLICATE`** (amends ADR 0015).
- **ABI:** syscalls 20–22 and error 18.
- **Dependencies:** none new (`message-queue` is a workspace crate with no dependencies).

## Known limitations
- No shared memory or submission/completion rings; messages are small and copied.
- **Waiting:** no waiting on several sources at once. A service serves one channel, and `wcd` lives as long as its one client.
- **No passing endpoints** in messages, so there are no reply channels and no naming or discovery.
- **`send` cannot wait for room:** a full queue is `Busy`, and the sender must retry.
- **Not yet a microkernel:** the VFS, FAT32, and the drivers are still in the kernel.
- **GitHub CI:** hasn't run M17 yet (not pushed).

## Next milestone
M18 — waiting on several channels, endpoint transfer, and a multi-client service, as specified in `docs/BUILD_SPEC.md`; not started. The post-M17 revision kept the network driver in the kernel and moved the protocol stack into a user-space service, which this milestone prepares (networking is now M19–M25).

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
