# ADR 0005: Timer and cooperative executor

- Status: accepted (M4)
- Date: 2026-09-28

## Context

M4 needs one QEMU-supported periodic timer with interrupt routing, an
interrupt handler that does nothing but minimal bookkeeping, a bounded
cooperative executor, and monotonic tick and uptime state. The paging layer
maps only owned RAM frames, so a timer that needs MMIO (LAPIC, HPET) would
first need a device-mapping API.

## Decision

- **Timer source:** the legacy 8259 PIC pair and the 8254 PIT.
  - The PICs are remapped to vectors 32–47, with every line masked except
    IRQ 0 (the cascade and slave lines too).
  - PIT channel 0 runs in mode 2 at a nominal 100 Hz (divisor 11931, which
    gives 100.007 Hz).
  - Only port I/O is needed. Verified under OVMF + QEMU 11.1.1: IRQ 0 is
    delivered after `ExitBootServices`.
- **Spurious interrupts:** IRQ 7 and IRQ 15 have handlers that check the
  in-service register. A genuine IRQ gets a normal EOI. A spurious IRQ 15
  acknowledges only the master's cascade line.
- **Interrupt handler:** the IRQ 0 handler calls `clock::tick` (atomic add),
  then `task::wake` (atomic store), then sends EOI. Nothing else.
- **Clock:** `clock.rs` is arch-neutral. It holds the tick counter and
  derives `Uptime { ticks, millis }` from `arch::TICK_HZ`.
- **Executor:** `task.rs` keeps a fixed array of `Option<&mut dyn Task>`
  slots, so it needs no heap.
  - Each round polls every live task once, in slot order.
  - A task that returns `true` is retired.
  - `spawn` fails with `SpawnError::Full` when every slot is taken.
- **Idle:** between rounds, the executor disables interrupts and checks the
  wake flag. If no wake is pending, it runs `sti; hlt`. A pending wake means
  "run another round now", so a tick that fires during a round is never lost.
- **Interrupt state:** `arch::init` disables interrupts. `arch::start_timer`
  (after the banner) programs the PIC and PIT and enables interrupts, once.
  The panic handler disables them first.
- **Normal boot:** after the timer starts, normal boot runs an executor with
  no tasks, which idles. Test images run their case with the timer already
  running.

## Consequences

- An idle system does about one round per tick. A task can get polled more
  often only by an extra interrupt; the executor has no "poll me again"
  request yet. At 100 Hz, polled serial input in M5 may need the COM1 IRQ or a
  re-poll request to keep up with pasted input.
- The PIC/PIT pair is single-CPU legacy hardware. SMP, APIC, IOAPIC, and HPET
  are deferred, and would need an MMIO mapping API and invariant updates.
- Tick-based uptime follows QEMU's emulated time under TCG, not wall-clock
  time, so tests must count ticks rather than measure time.
- Every image, including test images, now runs with the timer enabled, so the
  earlier test cases also exercise interrupts during their work.
