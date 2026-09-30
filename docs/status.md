# Axiom status

## Current milestone
M9 — process and address-space objects: complete

## Verified
- **Prerequisites** (on `41cdb2f`, before any M9 change): `docs/status.md` recorded M8 complete; `tools/ci.sh all` exit 0 (80 host tests, 13/13 QEMU cases, including every M7 and M8 case).
- `cargo test --workspace --exclude kernel` — pass, 90 host tests: `abi` 10, `elf-check` 24, `handle-table` 21 (2 new), `object-arena` 8 (new), `shell-core` 27.
  - **`object-arena`:** insert/get/mutate; the last release returns the object and stales the id (and there is no double release); a reused slot does not revive old ids; invalid ids; a full arena; reference-count overflow; generation wraparound retires the slot; iteration.
  - **`handle-table`:** `resolve` returns kind, rights, and object; `close_all` returns every object and stales every handle. `close` now returns the object.
- `tools/test-serial.sh process` — pass (33):
  - **50 cycles:** each spawns `user-hello` (exit 42), runs an embedded faulting program (#UD contained), and rejects a corrupted ELF. After every step, frames in use, user pages, address spaces, live objects (processes, threads, address spaces), kernel handles, and ring-0 stacks all equal the baseline (101 frames in use, 3 live objects).
  - **Address spaces:** two live processes have different roots and identical kernel halves (`kernel_half_matches`); the same user virtual page maps to different frames; the kernel's own table has no user pages.
  - **Waiting:** `wait` returns `Exited(42)`, and again on a second call. After `close`, `wait` returns `InvalidHandle`.
  - **Staleness and liveness:** once the process's last handle closes, its id is stale. Its thread stays live while a kernel thread handle remains, and goes stale once that is closed. A second close fails.
  - **Spawn rights:** grants of console WRITE+ADMIN, console ALL, or the heap (no `DUPLICATE`) are refused with `AccessDenied`, leaking nothing.
- `tools/test-serial.sh handles` — pass (33), 7 checks from ring 3: `duplicate` with a subset (then a write through the copy succeeds); escalation → `AccessDenied`; no `DUPLICATE` right → `AccessDenied`; unknown rights bits → `InvalidArgument`; `close`, then a second close and a write → `InvalidHandle` both; `yield` → OK; console references back to baseline afterwards.
- **Existing cases migrated to the process model, all passing:**
  - `user` and `user-negative` (embedded programs now run in processes);
  - `elf` (permissions read from the process's address space; teardown returns user pages, frames in use, and address spaces to baseline; the kernel table holds no user pages);
  - `elf-malformed` (a rejected image leaves frames, user pages, and address spaces unchanged);
  - `shell` (the new `objects` line: `…process 0, thread 0, address space 0); 3 objects live`).
- **Mutation checks** (each reverted; the cases pass again):
  - teardown skipping user-page frees → `process` fails at cycle 0 (`frames_in_use: 115` vs `108`, `user_pages: 14` vs `7`);
  - the `close` syscall keeping its reference → `handles` fails (6/7, console references not back at baseline);
  - a destroyed process forgetting its thread → `process` fails (`threads: 2` vs `1`, `kernel_stacks: 2` vs `1`).
- `cargo clean` then `tools/ci.sh all` — exit 0: fmt, metadata, 16 clippy runs with `-D warnings` (the workspace plus all 15 kernel test features), 90 host tests, the release image, and 15/15 QEMU cases. `tools/test-serial.sh --release` — 15/15.
- `tools/run-qemu.sh` driven through stdin (normal image) — `mem` before (101 frames in use); `usermode` ×2 (each `hello from user mode`, exit 42); `objects` (3 handles, 3 objects live); `mem` after (still 101 frames in use; 125 allocated, 12 free-listed; 0 user pages in 0 address spaces); `echo`; `reboot`. No panic or exception.
- **Ubuntu 24.04 container matching the CI runner** (QEMU 8.2.2, Ubuntu OVMF), `tools/ci.sh all`: `ci.sh exit=0` — all checks, 90 host tests, 15/15 QEMU cases (`test process: ok, 50 spawn/wait/destroy cycles with no leaks`, `test handles: 7 checks passed`).
- **Reviewed against `docs/ARCHITECTURE.md`:**
  - §3: the kernel owns address spaces, page tables, and frame ownership;
  - §4: handles resolve through the holder's own table, and rights reduce on duplicate and transfer;
  - §7: a process is a composition of an address space, a handle space, and a thread;
  - §8: frames → address-space mappings; the kernel enforces page-table ownership.

  No conflicts. Liveness is implemented; revocation (§4 step 5) is not.

## Changed
- `crates/object-arena/` — new crate: `Arena<T, N>` and `ObjectId`, with 8 host tests
- `crates/handle-table/src/lib.rs` — `resolve`, `close_all`; `close` returns the object; 2 new tests
- `crates/abi/src/lib.rs` — `ObjectKind::{Process, Thread, AddressSpace}` (5–7); syscalls `CLOSE = 3`, `DUPLICATE = 4`, `YIELD = 5`
- `Cargo.toml`, `Cargo.lock`, `crates/kernel/Cargo.toml` — `object-arena`; `test-process` and `test-handles` features
- `crates/kernel/src/memory/frame.rs` — free list (1,024), `free` with checks, `Frame::reclaim`, frames in use
- `crates/kernel/src/arch/x86_64/paging.rs` — per-address-space level-4 tables sharing the kernel half; the kernel-half freeze; `map_user_page`/`user_access` per root; `destroy_address_space` freeing pages and tables; `activate`; test-only `kernel_half_matches` and `user_frame`
- `crates/kernel/src/memory.rs` — live address-space registry, create/destroy/activate/`kernel_root`, per-root user mapping and access, and new statistics
- `crates/kernel/src/objects.rs` — rewritten: `Object` (console, kernel task, heap, process, thread, address space) in an arena; the kernel handle table of `ObjectId`s; delegation with references; the release worklist and out-of-lock finalization; statistics
- `crates/kernel/src/process.rs` — new: `spawn` (validate first, grants as entry arguments, rollback), `wait`, `close`, `configure`, `delegate_into`, `thread_handle`, `address_space_root`, and test helpers
- `crates/kernel/src/usermode.rs` — rewritten: ring-0 stack pool (8 slots), `run_thread` (CR3 switch and per-thread `RSP0`), syscall dispatch through the running process's table, the `close`/`duplicate`/`yield` syscalls, and `UserContext` as a process-handle wrapper
- `crates/kernel/src/loader.rs` — `map_segments` into an address space; `load`/`run_image` via `spawn`/`wait`
- `crates/kernel/src/arch/x86_64/ring3.rs` — test programs `dup_write` and `close_twice`
- `crates/kernel/src/shell.rs` — `objects` reports all kinds and live objects; `mem` shows the new statistics
- `crates/kernel/src/main.rs` — `process` module
- `crates/kernel/src/qemu_tests.rs`, `qemu_tests/process.rs`, `qemu_tests/handles.rs` — new cases; `user_negative.rs`, `elf.rs`, `elf_malformed.rs` — migrated to per-process checks
- `tools/test-serial.sh` — `process` and `handles` cases; new `objects` line
- `docs/adr/0011-processes-and-reclamation.md` — new
- `docs/invariants.md` — F2 and F4 rewritten; F6, P6, P7, and O1–O5 new; P3, P4, A6, H4, H7, U1, U5, U7, U9, and U11 updated
- `README.md` — commands, test cases, and layout
- `docs/status.md` — this ledger

## Decisions
- **Frame reclamation:** a bounded free list with checked frees and a reclaim-only unsafe token constructor; frames in use drive leak checks — [ADR 0011](adr/0011-processes-and-reclamation.md), F2/F4/F6.
- **Per-process level-4 tables:** each shares the kernel half by copying entries 256–511. The kernel half freezes at the first address space, so all kernel-managed mappings (including the ring-0 stack pool) exist before then. Address spaces get no identity-mapped entry 0 — P6, P7.
- **Reference-counted object arena:** handle tables store `ObjectId`s; the last reference destroys, and destruction runs outside the lock — O1–O5.
- **Kernel as parent:** `spawn` validates first and passes granted handles as entry arguments (`rdi`…). `wait` runs the child to completion until M10 brings blocking waits. `spawn` and `wait` are kernel APIs, not syscalls, until M12.
- **Syscalls:** `close`, `duplicate`, and `yield` (a no-op until M10), frozen in `abi` — ADR 0011.
- **Per-thread ring-0 stacks:** from a pool of 8, replacing M7's single entry stack. The raw context pointer is replaced by a running-process `ObjectId`.
- **Dependencies:** no external dependencies added (one in-workspace crate).

## Known limitations
- **No concurrency:** one running thread and no preemption; a program that never makes a syscall stalls the kernel (M10).
- **`wait` runs the child synchronously;** there is no blocking or user-space `spawn`/`wait` yet.
- **Fixed limits:** 16 address spaces, 8 threads, 64 live objects, 16 handles per process, and 1,024 free-list entries (beyond which frees leak, counted).
- **Frozen kernel half:** a future kernel mapping outside the existing level-4 entries is refused.
- **No revocation;** boot objects live forever.
- **GitHub CI:** hasn't run this work yet (not pushed).

## Next milestone
M10 — preemptive user scheduling and blocking waits, as revised in `docs/BUILD_SPEC.md` after M9 (per-thread kernel contexts, kernel as a thread, deferred stack reclamation, non-blocking `try_wait` for the shell, `read` syscall); not started.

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
