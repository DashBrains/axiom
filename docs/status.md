# Axiom status

## Current milestone
M10 — preemptive user scheduling and blocking waits: complete

## Verified
- **Prerequisites** (on `bd1b31a`, before any M10 change): `docs/status.md` recorded M9 complete; `tools/ci.sh all` exit 0 (90 host tests, 15/15 QEMU cases, including `process`, with 50 leak-free spawn/destroy cycles, and `handles`).
- `cargo test --workspace --exclude kernel` — pass, 91 host tests: `abi` 11 (1 new, `syscall_numbers_are_frozen`), `elf-check` 24, `handle-table` 21, `object-arena` 8, `shell-core` 27.
- `tools/test-serial.sh sched` — pass (33):
  - **A spinner does not freeze the kernel:** with an endless `Spin` running, a kernel executor task was polled 19 times in 10 ticks while the spinner was charged 9 ticks (debug; 20 and 10 in release). The `user-hello` ELF then ran to exit 42 beside it, and the spinner was still running. Closing its process (kill) freed its scheduler slot and returned every M9 count to baseline.
  - **Two spinners:** a spin count is calibrated to take about 8 ticks alone. Two spinners started together were charged 12 and 11 ticks; the second had progressed before the first finished; both exited 0.
  - **Sleeper:** `sleep(20)` beside an endless spinner took at least 20 ticks and was switched in 2 times (start and wake); a polling sleeper would have run every round.
  - **Kill while blocked:** a sleeper blocked with an unreachable deadline was killed; its slot is `Free` and counts are at baseline.
  - **`read` validation (before any blocking):** no `READ` right → `AccessDenied`; too long, unmapped, read-only (the code page), and kernel-half buffers → `InvalidArgument`; an empty read → 0 at once; `sleep(0)` → 0.
  - **SIMD policy:** `xorps` → #UD and `fninit` → #NM, both contained.
  - The M9 `Counts` baseline (frames in use, user pages, address spaces, live objects per kind, kernel handles, ring-0 stacks) holds after every step.
- `tools/test-serial.sh input` (interactive; QEMU status 0 after `reboot`) — pass:
  - A `Reader` thread blocked in `read` had 0 switch-ins over 20 quiet ticks.
  - The harness then sent `xyz\n` while the real shell task ran beside the reader. The shell left the input alone; the reader was woken once, printed `got: xyz`, and exited 4.
  - Afterwards the shell took input again (`echo shell` → `shell`), then `reboot`.
- `tools/test-serial.sh shell` — pass. `usermode` now prints `usermode: started` and returns to the prompt at once. The child's output follows, and the shell reports `usermode: exited with 42` with a new prompt; the harness waits for that report (`@text` step).
- **Existing cases, all passing unchanged:** `user` (ticks taken in ring 3), `user-negative` (24 checks), `elf`, `elf-malformed`, `process` (50 cycles at baseline), `handles`, `timer`, and the M1–M4 cases.
- **Mutation checks** (each reverted; the cases pass again):
  - timer not preempting ring 3 → `sched` times out (the spinner freezes the kernel);
  - input-blocked threads always ready (polling) → `input` panics: `blocked reader switched in without input`;
  - deadlines ignored → `sched` fails at the sleeper;
  - kill not removing the thread from the scheduler → `sched` fails at the first kill;
  - SIMD left enabled → `sched` fails the #UD/#NM check;
  - `read` not requiring a writable buffer → `sched` times out (the read-only-buffer probe blocks instead of failing);
  - the shell ignoring a waiting reader → `input` fails: the shell consumes `xyz` (`unknown command`), and the reader never finishes.
- `cargo clean` then `tools/ci.sh all` — exit 0: fmt, metadata, 18 clippy runs with `-D warnings` (the workspace plus all 17 kernel test features), 91 host tests, the release image, and 17/17 QEMU cases. `tools/test-serial.sh --release` — 17/17.
- `tools/run-qemu.sh` driven through stdin (normal image):
  - `mem` (101 frames in use);
  - `usermode` twice (each `usermode: started`, `hello from user mode`, `usermode: exited with 42`), with `uptime` between;
  - `objects` (3 handles, 3 objects live);
  - `mem` after (still 101 frames in use; 0 user pages in 0 address spaces);
  - `echo still here`, then `reboot`.

  No panic or exception.
- **Ubuntu 24.04 container matching the CI runner: not verified.** The run installed QEMU 8.2.2, then died during `tools/ci.sh all` (Docker: `error waiting for container: unexpected EOF`) when the host disk ran out of space. It must be rerun before pushing.
- **Reviewed against `docs/ARCHITECTURE.md`:**
  - §7: a thread is now a schedulable execution context, and the kernel enforces CPU use by preempting ring 3;
  - §3: the kernel owns waits and timers;
  - §4: `read` goes through a handle with the `READ` right.

  No conflicts. The scheduler is a fixed round-robin policy; the scheduling classes in §7 remain future work.

## Changed
- `crates/kernel/src/scheduler.rs` — new: 9 thread slots (8 user plus the kernel thread), states, round-robin `switch_to_next` (sets `RSP0`, CR3, and the running process), `start`/`reap`/`remove`, `preempt`/`yield_now`/`block_current`/`finish_current`, `run_user_threads`/`kernel_yield`, input ownership, and per-thread tick and switch-in counters
- `crates/kernel/src/arch/x86_64/ring3.rs` — rewritten entry and exit: `prepare_user_stack`, the `user_start` trampoline, and naked `switch_context`. Exit and faults finish the thread through the scheduler. `copy_to_user` is new. `enter`, `RESUME_RSP`, `ACTIVE`, and the result statics are gone. New test programs: `reader`, `sleeper`, `simd`, `x87`
- `crates/kernel/src/arch/x86_64/interrupts.rs` — naked timer entry saving all registers, with ring-3-only preemption; the COM1 receive handler (vector 36)
- `crates/kernel/src/arch/x86_64/mod.rs` — `disable_simd` at init; `switch_address_space`
- `crates/kernel/src/arch/x86_64/paging.rs` — lock-free `switch_root` for the scheduler; the unused `activate` removed
- `crates/kernel/src/arch/x86_64/pic.rs`, `serial.rs` — IRQ 4 unmasked; UART receive interrupt, OUT2, and 1-byte FIFO trigger
- `crates/kernel/src/arch/mod.rs` — exports `switch_address_space`
- `crates/kernel/src/console.rs` — lock-free 256-byte input ring filled by `receive_interrupt`; `input_available`; `try_read_byte` pops from the ring
- `crates/kernel/src/usermode.rs` — `run_thread` removed; `set_running`; the `read` and `sleep` syscalls; `yield` really yields; `write`/`read` share handle and buffer validation; `UserContext` is test-only and gains `start`/`try_wait`/`wait`/`slot`
- `crates/kernel/src/process.rs` — `start`, non-blocking `try_wait`, and `wait` built on them (test kernels); `thread_slot`
- `crates/kernel/src/objects.rs` — `Process.kernel_stack`; process destruction removes the thread from the scheduler first
- `crates/kernel/src/memory.rs` — the unused `activate` removed
- `crates/kernel/src/task.rs` — the idle step runs user threads before halting
- `crates/kernel/src/shell.rs` — asynchronous `usermode` (one child, polled with `try_wait`, exit reported with a new prompt); the shell leaves input to a waiting reader
- `crates/kernel/src/loader.rs` — `start_ramdisk_program`; `run_ramdisk_program`/`run_image` test-only
- `crates/kernel/src/main.rs` — the `scheduler` module and `scheduler::init` at boot
- `crates/abi/src/lib.rs` — `READ = 6`, `SLEEP = 7`, and the new `YIELD` semantics; ABI freeze test
- `crates/kernel/Cargo.toml` — `test-sched`, `test-input` features
- `crates/kernel/src/qemu_tests.rs`, `qemu_tests/sched.rs`, `qemu_tests/input.rs` — new cases; `Counts` shared with `qemu_tests/process.rs`
- `tools/test-serial.sh` — `sched` and `input` cases; `input` uses the pipe chardev; `@text` shell steps; new `usermode` expectations
- `docs/adr/0012-preemptive-scheduling-and-blocking.md` — new
- `docs/invariants.md` — S1–S7 new; P7, A1, I1, I2, I3, I4, I6, I7, I8, C1, C2, U4, U5, U7, U8, U9, and O4 updated
- `README.md` — `usermode` behavior, the `sched` and `input` cases, and interactive harness notes
- `docs/status.md` — this ledger

## Decisions
- **Scheduler:** fixed-slot round-robin over the 8 ring-0 stack slots plus the kernel thread. A thread's context is a saved stack pointer; its ring-3 state is the frame on its own ring-0 stack — [ADR 0012](adr/0012-preemptive-scheduling-and-blocking.md).
- **Preemption only from ring 3;** kernel code and syscalls give up the CPU only at explicit, lock-free points — S1, S2. The timer uses a naked entry, because an `x86-interrupt` handler cannot switch stacks.
- **The boot context is the kernel thread:** always ready, it runs the executor and runs user threads from its idle step — S3.
- **Deferred reclamation:** finished threads switch away for good; the kernel thread reaps them, and destruction removes a thread from the scheduler before releasing anything — S4, S5.
- **Input:** the COM1 receive interrupt fills a lock-free ring. A user thread waiting in `read` owns the input; otherwise the shell does — C1.
- **SIMD/FPU disabled** (#UD/#NM contained) instead of saved per thread — I7.
- **ABI:** `read = 6`, `sleep = 7`, and `yield` now yields, all frozen (rule 9).
- **Blocking waits:** user threads block on input and deadlines. The kernel waits for children by polling `try_wait` (shell) or a `try_wait`/`kernel_yield` loop (tests). User-space `wait` arrives with M12.
- **Dependencies:** none added.

## Known limitations
- **Round-robin only:** no priorities, time slices longer than a tick, or accounting beyond ticks charged. A busy kernel executor lengthens every user thread's wait.
- **The shell needs the COM1 receive interrupt;** there is no polling fallback.
- **Input limits:** the ring holds 255 bytes and drops the rest. `read` returns at most 256 bytes per call. Input typed before a reader blocks goes to the shell.
- **Shell children:** `usermode` runs one child at a time, and its exit report follows any partly typed line.
- **`sleep`:** with a huge tick count, the thread sleeps until killed.
- **No SIMD for user programs;** no per-thread FPU state.
- **Fixed limits:** 8 user threads, 16 address spaces, 64 live objects, 16 handles per process, and 1,024 free-list entries.
- **Not yet:** user-space `spawn`/`wait` (M12), SMP, signals, and revocation.
- **GitHub CI:** hasn't run this work yet (not pushed).

## Next milestone
M11 — VFS and writable RAM filesystem, as specified in `docs/BUILD_SPEC.md`; not started.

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
- M10 — preemptive user scheduling and blocking waits: complete (Linux container check pending)
