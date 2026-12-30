# ADR 0034: Target architectures and kernel execution

- Status: accepted
- Date: 2026-12-28

## Decision

Target 64-bit x86-64 and ARM64. Bring up x86-64 first in the early milestones
and account for ARM64 from the start. QEMU is the reference machine for each
architecture. ARM64 qualification under QEMU is required for 1.0. A physical
ARM64 board is a stretch goal. Apple hardware and 32-bit systems are outside
the target.

Use one directory per supported architecture under `kernel/src/arch/`. Keep
processor-specific mechanisms behind that boundary so common kernel code can
work on another CPU architecture. See [Axiom design](../DESIGN.md).

Interrupt and fault paths do bounded work, allocate nothing, and avoid locks an
interrupted thread might hold. Entering idle preserves a wake that arrives
between the last runnable check and sleep. Fatal reporting can write without waiting for
the ordinary console lock. User mappings use initialized frames and enforce
write xor execute. A user fault stays within its protection boundary. A
scheduler switch never carries a lock, and resources are reclaimed after the
thread has stopped using them. The early SMP design uses one kernel lock and
releases it before any blocking path, page fault, pager wait, or wait for
another CPU.

## Why and alternatives

Putting CPU details in common code would make the second architecture inherit
x86-64 entry and interrupt assumptions. Waiting for the normal console lock
would risk losing the panic report if the fault interrupted its holder.
Reclaiming a live stack or mapping could let another task reuse memory still
in use.

## Consequences

Each platform must prove its isolation, interrupt, idle-wake, and fault paths.
The x86-64 kernel has a dedicated double-fault stack, separate process page
tables that share supervisor mappings, and checked reuse of physical frames.
Frame ownership passes through tokens. The boot alias serves page-table
access, initialization of freshly allocated frames, and checked copies of
firmware RAM during interrupt setup. The local APIC supplies the tick,
and the I/O APIC routes COM1. The x86-64 adapter binds vectors for PCI
message delivery. [x86-64 interrupt design](0055-x86-64-interrupts-and-acpi.md)
The `shell-core` library keeps command and line handling host-testable,
outside the interrupt path.

## Until replaced

- The kernel architecture interface replaces the concrete x86-64 exports with an architecture contract. That work specifies the contract's details.
- Threads replace the single-thread-per-process model. [ADR 0059](0059-threads-thread-local-storage-and-vector-state.md) decides this. It has already replaced the prohibition on x87 and SIMD in user mode: programs may use x87, SSE, and SSE2, and AVX stays off.
- User-space device access defines driver ownership of interrupt objects and when a vector may be reused.
- Early SMP replaces the one-CPU scheduling assumption. Keep the lock and deferred reclamation rules.
- Memory objects and delegated process control extend the present page-table and process model. The memory and fault ADRs specify the new guarantees, and [ADR 0063](0063-delegated-process-control.md) specifies process control, which is not built yet.

## Evidence and history

[The layout checker](../../tools/check-layout.sh) checks architecture-specific
assembly and crate use in the kernel. Current checks include F1–F6, P1–P7,
A5–A6, I1–I8, U1–U9, and S1–S7 in [Invariants](../invariants.md), plus
`memory`, `breakpoint`, `page-fault`, `double-fault`, `timer`, `user`,
`user-negative`, `process`, `sched`, and `input` in
[the QEMU runner](../../tools/test-serial.sh). The ARM64 gates supply separate
evidence for the target.

Restates surviving rules from
[0003](../archive/adr/0003-exception-and-panic-path.md),
[0004](../archive/adr/0004-memory-foundation.md),
[0005](../archive/adr/0005-timer-and-cooperative-executor.md),
[0006](../archive/adr/0006-interactive-serial-shell.md),
[0009](../archive/adr/0009-ring-3-and-syscall-boundary.md),
[0011](../archive/adr/0011-processes-and-reclamation.md), and
[0012](../archive/adr/0012-preemptive-scheduling-and-blocking.md).
