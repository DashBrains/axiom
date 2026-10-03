# Axiom status

## Current milestone
M18 — waiting on several channels, endpoint transfer, and a multi-client service: complete

## Verified
- **Prerequisites** (on `b611249`): `docs/status.md` recorded M17 complete (commit `7add3af`), with `ipc` and `service` passing on macOS and in the Ubuntu 24.04 container. The post-M17 revision kept the network driver in the kernel and placed the stack in a user-space service, which this milestone prepares.
- **Acceptance — `tools/test-serial.sh services`:** pass (33), 42 checks from ring 3 through syscall proxies.
  - **`wait_any`:**
    - it returns the index of the endpoint with a message (1 of 3);
    - an endpoint whose peer is gone is ready too;
    - waiting takes nothing (the message is then received);
    - a zero timeout polls (`TimedOut`), and a 5-tick timeout returns `TimedOut` after at least 5 ticks;
    - refused before waiting:
      - an empty set, 9 endpoints, or a set outside the user window (`InvalidArgument`);
      - a directory handle (`WrongKind`);
      - an endpoint without `READ` (`AccessDenied`);
      - a stale handle (`InvalidHandle`);
    - between two processes: a blocked waiter gets 0 switch-ins over 10 quiet ticks, until another process sends on its third endpoint (index 2); the peer's death wakes it too.
  - **Endpoint transfer:**
    - a received endpoint works, with only the rights sent (resending it is `AccessDenied`);
    - refusals:
      - an endpoint sent into its own queue (`InvalidArgument`);
      - an endpoint whose queue holds an endpoint cannot travel (`Busy`);
      - nothing carrying endpoints enters the queue of an endpoint in transit (`Busy`), while plain messages do;
      - the two-endpoint cycle is refused (`Busy`);
    - an allowed structure (two endpoints, each queued in another channel) is destroyed once no handle reaches it;
    - the counts the rules read come back down: after the queued endpoint is received, its holder travels again; one received out of a queue takes endpoints again; and so does one drained from a destroyed queue;
    - a file queued in an endpoint queued in another stays alive until the process holding the outer endpoint is destroyed, and then every object is freed.
  - **The boot service** (started by the test with `services::start`):
    - two clients connect and are served while both are connected;
    - a client destroyed with a request queued does not stall the other;
    - a client that sends requests without reading is disconnected (its next send is `PeerClosed`), keeps the 4 replies it was sent, and the others are still served;
    - with 6 more connections (7 in all), the next is refused by closing it (`PeerClosed`), and the held connections are served;
    - `wc disk/notes/todo.txt`, started by `loader::start_program` (as `usermode` starts programs) with exactly one free ring-0 stack, prints `1 3 13 disk/notes/todo.txt` and exits 0. It could only do that through the running service;
    - `services::stop` wakes a client blocked in `receive` with `PeerClosed`, and later connections are `PeerClosed`.
  - **Afterwards:** every count is back at its baseline (taken before the service started).
- **Acceptance — `tools/test-serial.sh service`:** pass (0; interactive). Through `sh`, which passes slot 2:
  - `wc` connects to the boot service for `todo.txt` (`1 3 13`) and `big.bin` (`391 1955 100000`);
  - a directory, a missing file, and no argument are refused as before;
  - `objects` is identical before and after: `6/64 handles in use (… channel 1, process 1 …); 9 objects live` (the service and the kernel's connect endpoint).
- **The existing cases under the boot service:**
  - `shell` checks `Axiom: services: wcd started` and the new `objects` line;
  - `userland` checks the `objects` line twice and `mem` with one address space twice (identical frames);
  - `ipc` now expects `InvalidArgument` for an endpoint sent into its own queue (it was `WrongKind`);
  - every kernel-test image still starts without a service, so the `spawn` case's "every ring-0 stack" check is unchanged.
- `cargo test --workspace --exclude kernel` — pass, 230 host tests (`abi`'s frozen-number and error tests now cover syscall 23, error 19, and the new constants).
- **Mutation checks** (each applied by script, which asserts that its replacement matched, then reverted; the tests pass again):
  - each of the three transfer rules removed → `services` fails at its refusal check;
  - `receive` not lowering `holds` → `once its endpoint is received, an endpoint travels again`;
  - `receive` not lowering `queued_in` → `and one received out of a queue takes endpoints again`;
  - a destroyed endpoint not lowering `queued_in` → `an endpoint drained from a destroyed queue takes endpoints again`.
  - **Gaps found and closed:** the last three were not caught at first; the three count checks were added for them.
  - `wait_any` not treating a lost peer as ready, or the scheduler ignoring deadlines → `services` times out;
  - `wcd` keeping clients whose replies fail → `never disconnected`;
  - `usermode` not passing the connect endpoint → `wc reaches the running service with no thread to start its own`.
  - **Not caught, by design:** `wait_any` leaving its registrations on the endpoints that were not ready. Stale registrations only cause spurious wakes, which every wait absorbs by re-checking, so nothing observable changes; removal is hygiene.
- **Final runs:**
  - `cargo clean`, then `tools/ci.sh all` — exit 0: layout ok, fmt, metadata, 29 clippy runs (the workspace plus all 28 kernel test features), 230 host tests, the release image, and 31/31 QEMU cases (`services` new).
  - `tools/test-serial.sh --release` — 31/31.
  - **Ubuntu 24.04 container matching the CI runner** (QEMU 8.2.2, Ubuntu OVMF; source copied without `target/`): `tools/ci.sh all` exit 0 — layout ok, 29 clippy runs, 230 host tests, 31/31 QEMU cases. The boot archive (14 programs) is byte-identical on both hosts: SHA-256 `9b520f27…c86d06`.
- **Interactive smoke test:** `tools/run-qemu.sh` (normal image), driven through stdin:
  - boot prints `Axiom: services: wcd started`;
  - `objects` shows the service (`6/64 handles … channel 1, process 1 …; 9 objects live`), and `mem` shows 576 frames in use (the service's 8 user pages in 1 address space);
  - in `usermode sh`, `write /notes.txt alpha beta` and `wc /notes.txt` give `1 2 11`, and `wc /disk/README.TXT` gives `1 8 45`, both through the running service; then `exit`;
  - `objects` and the 576 frames are unchanged, and `reboot`.

  No panic.
- **Reviewed against `docs/ARCHITECTURE.md`:**
  - **§6:** channels now carry endpoints with delegation rights only and specified failure semantics, and §12's service lifecycle has a first, minimal form (started with the kernel shell, reported and closed when it ends, not restarted).
  - The VFS, FAT32, and the drivers remain kernel-resident.

## Changed
- `protocols/kernel-abi/src/lib.rs` — `WAIT_ANY` (23), `TimedOut` (19), `channel::MAX_WAIT` and `FOREVER`, `process::SERVICES_SLOT` (2), `send`'s endpoint rules; tests.
- `kernel/src/ipc/mod.rs` — `holds` and `queued_in` per endpoint, waiter removal, readiness, finalization lowering `queued_in`; `kernel_pair` for boot services.
- `kernel/src/syscall/ipc.rs`, `syscall/mod.rs` — endpoint transfer under the three rules; counts kept on send and receive; `wait_any`.
- `kernel/src/scheduler/mod.rs` — `Block::Message { deadline }`.
- `kernel/src/objects/mod.rs` — the release batch covers one level of nested endpoints (72).
- `kernel/src/process/services.rs` — new: start, connect endpoint, reap, and (test kernels) stop.
- `kernel/src/process/loader.rs` — `program_image`; `start_program` grants the connect endpoint in slot 2.
- `kernel/src/console/shell.rs` — starts the boot services; polls them.
- `kernel/src/tests/services.rs`, `tests/mod.rs`, `tests/proxy.rs`, `tests/ipc.rs` — the `services` case; proxy `wait_any`; the updated `ipc` expectation.
- `kernel/Cargo.toml` — `test-services`.
- `kernel/src/process/usermode.rs` — `UserContext::handle` also for `test-services`.
- `runtime/native/src/lib.rs` — `wait_any`.
- `system/shell/sh/src/main.rs` — passes slot 2.
- `system/utilities/wcd/src/main.rs` — the multi-client service (connect requests, `wait_any`, disconnecting slow clients).
- `system/utilities/wc/src/main.rs` — connects through slot 2, falling back to its own `wcd`.
- `system/utilities/edit/core/src/file.rs` — `TimedOut` in its messages.
- `tools/test-serial.sh` — the `services` case; the boot service in the `shell`, `userland`, and `service` expectations.
- `docs/adr/0021-multi-source-waits-endpoint-transfer-services.md` — new.
- `docs/invariants.md` — X5–X7 new; X1, X2, X4, and A6 updated.
- `README.md` — the boot service, `wc`, the cases, and the layout.
- `docs/status.md` — this ledger.

## Decisions
All recorded in [ADR 0021](adr/0021-multi-source-waits-endpoint-transfer-services.md):
- **`wait_any`** over at most 8 endpoints, with a relative timeout (`TimedOut`). It takes nothing; readiness is a message or a lost peer. Only channel endpoints may join today; M19's frame handle can join on the same terms.
- **Endpoint transfer under three local rules** (not the destination itself; no endpoints in the endpoint's queue; destination not in a queue). This makes reference cycles impossible (proof in the ADR) and keeps nesting one level deep, which bounds release chains.
- **Boot services:** the kernel shell starts `/bin/wcd` and keeps its connect endpoint. `usermode` grants it in slot 2, and `sh` passes it on. The kernel reports and closes a service that ends; nothing restarts it. Kernel-test images start none unless a test does.
- **The multi-client service:** connect requests carry the client's endpoint. Up to 7 clients are served together, and clients that stop reading are disconnected.
- **ABI:** syscall 23, error 19, `MAX_WAIT`, `FOREVER`, and `SERVICES_SLOT`.
- **Dependencies:** none new.

## Known limitations
- **One boot service,** started with the kernel shell, not supervised or restarted, and reachable through one slot. M20 decides how the network service is reached (a second slot or a broker).
- **At most 8 endpoints per wait,** so a service serves 7 clients at once.
- **Conservative transfer rules:** some safe patterns are refused (`Busy`).
- **No shared memory or rings,** and `send` cannot wait for room.
- **Not yet a microkernel:** the VFS, FAT32, and the drivers are still in the kernel.
- **GitHub CI:** hasn't run M18 yet (not pushed).

## Next milestone
M19 — VirtIO network device, bounded packet buffers, and frames for a user-space service, as specified in `docs/BUILD_SPEC.md`; not started.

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
