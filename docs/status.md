# Axiom status

## Current milestone
M4 — timer and cooperative execution: complete

## Verified
- `tools/test-serial.sh` before any M4 change — pass, 7/7; M3 prerequisite confirmed on `efc81cc` (plus the uncommitted post-M3 `BUILD_SPEC.md` revision that defines M4)
- `tools/test-serial.sh timer` — pass, status 33: `test timer: 10 ticks (100 ms at 100 Hz), tasks polled 11 and 11 times in 11 rounds, finite task retired after 3 polls, full executor rejects spawn`
  - Timer IRQ 0 is delivered under OVMF after `ExitBootServices`, which was the M4 plan's explicit stop condition; no revision needed
  - The case asserts that:
    - ticks advanced ≥ 10;
    - uptime never decreased across reads, and each task saw non-decreasing ticks;
    - both tasks made progress with equal poll counts (differ by ≤ 1, and equal the round count);
    - the finished task was polled exactly 3 times and retired;
    - `rounds ≤ 2 × ticks + 2` (the executor sleeps);
    - a full executor returns `SpawnError::Full`.
- Mutation checks:
  - executor `idle()` made a no-op — the case failed (`executor did not sleep: 148636 rounds in 10 ticks`, status 35);
  - timer handler without EOI — the case failed (`QEMU did not exit within 10s`);
  - both changes reverted, and the case passes again.
- `cargo clean && cargo build --workspace` then `tools/test-serial.sh` — pass, 8/8 (`boot`, `breakpoint`, `panic`, `page-fault`, `double-fault`, `memory`, `heap-oom`, `timer`; ~25 s); all earlier cases now run with the timer enabled
- `tools/test-serial.sh --release` and `tools/test-serial.sh` ×2 more — pass, 8/8 each time
- `tools/run-qemu.sh` — pass; normal image printed the banner and memory summary, then ran >20 s with interrupts enabled and no `KERNEL PANIC` or `EXCEPTION`; QEMU's host CPU use was ~1% (0.05 s CPU over 5 s), so the idle executor halts between ticks
- `cargo clippy --workspace --all-targets -- -D warnings` — pass
- `cargo clippy --workspace --all-targets --features kernel/<f> -- -D warnings` for all eight test features (`qemu-test`, `test-breakpoint`, `test-panic`, `test-page-fault`, `test-double-fault`, `test-memory`, `test-heap-oom`, `test-timer`) — pass, no warnings
- `cargo build -p kernel --features test-timer,test-memory` — rejected at compile time (at most one case), as intended
- `cargo fmt --all --check`, `cargo metadata --format-version 1 --no-deps`, `tools/build-image.sh --release` — pass
- No host unit-test crate exists yet (planned for M5); there are no workspace unit tests to run
- Reviewed against `docs/ARCHITECTURE.md` — consistent: §7 (the prototype begins with cooperative kernel tasks; preemption and user threads come later) and §11 (early platform-critical interrupt code stays privileged)

## Changed
- `crates/kernel/src/arch/x86_64/pic.rs` — new; 8259 remap to vectors 32–47, masks (IRQ 0 only), EOI, and in-service check for spurious IRQs
- `crates/kernel/src/arch/x86_64/pit.rs` — new; PIT channel 0, mode 2, `TICK_HZ = 100`
- `crates/kernel/src/arch/x86_64/interrupts.rs` — timer handler (vector 32) and spurious IRQ 7/15 handlers (vectors 39 and 47)
- `crates/kernel/src/arch/x86_64/mod.rs` — `init` disables interrupts first; `start_timer` (once); `disable_interrupts`, `enable_interrupts`, `enable_interrupts_and_wait` (`sti; hlt`); updated `halt_forever` safety comment
- `crates/kernel/src/arch/mod.rs` — exports the timer and interrupt-control API
- `crates/kernel/src/clock.rs` — new; atomic tick counter, `ticks()`, and `uptime()` (the `uptime` data source)
- `crates/kernel/src/task.rs` — new; `Task`, `TaskContext`, the fixed-capacity round-robin `Executor` (`spawn`, `run_until`, `run`, `live_tasks`), `SpawnError`, and the interrupt-safe `wake` with its idle protocol
- `crates/kernel/src/main.rs` — starts the timer after the banner; normal boot runs an empty executor instead of halting; the panic handler disables interrupts first
- `crates/kernel/src/qemu_tests.rs`, `crates/kernel/src/qemu_tests/timer.rs` — new `timer` case
- `crates/kernel/Cargo.toml` — `test-timer` feature
- `tools/test-serial.sh` — `timer` case
- `docs/invariants.md` — A1 and A5 updated; new interrupt-context invariants I1–I7
- `docs/adr/0005-timer-and-cooperative-executor.md` — new
- `README.md` — boot behavior, test case, and checks
- `docs/status.md` — this ledger

## Decisions
- PIT + 8259 PIC at a nominal 100 Hz; port I/O only, with no MMIO or paging changes — [ADR 0005](adr/0005-timer-and-cooperative-executor.md)
- The IRQ 0 handler only does an atomic tick, an atomic wake, and EOI; spurious IRQ 7/15 are handled by the 8259 rules — ADR 0005, invariant I1
- A fixed-capacity executor over borrowed `&mut dyn Task` slots (no heap); one round polls each live task once, and finished tasks are retired — ADR 0005
- Idle protocol: check the wake flag with interrupts off, then `sti; hlt` — invariant I4
- Interrupts are enabled once, after full PIC/PIT/IDT setup; fatal paths disable them — invariants I2, I5
- Every image (normal and test) runs with the timer on, so earlier cases now exercise interrupts too — ADR 0005
- No new dependencies (interrupt control uses the existing `x86_64` crate)

## Known limitations
- An idle executor polls about once per tick (100 Hz); there is no "poll again" request yet, which may limit polled serial input in M5 (ADR 0005)
- Normal boot runs no tasks yet; the `Task`/`spawn` API and `clock::uptime` are only used by the `timer` case (marked `allow(dead_code)` with reasons)
- Uptime is tick-based at the nominal 100 Hz (the real rate is 100.007 Hz); under QEMU TCG, it follows emulated time, not wall-clock time
- Single CPU and legacy PIC/PIT only; APIC, IOAPIC, HPET, and SMP are deferred
- Only verified on macOS arm64 with QEMU 11.1.1

## Next milestone
M5 — interactive serial shell; do not start automatically

## History
- M0 — reproducible project scaffold: complete (commit `3f655f5`)
- M1 — serial boot proof: complete (commit `1fb7770`)
- M2 — exception and panic foundation: complete (commit `91aafc1`)
- M3 — memory foundation: complete (commit `efc81cc`); `BUILD_SPEC.md` then revised for M4–M7 (commit `c66916c`)
