# ADR 0003: Exception and panic path

- Status: accepted (M2)
- Date: 2026-09-28

## Context

M2 needs an IDT with breakpoint, page-fault, and double-fault handlers, and a
panic handler that prints diagnostics without a heap and then exits QEMU (test
images) or halts (normal images). Exceptions can arrive while ordinary code is
printing, so these paths must never wait for the console. A kernel stack
overflow must produce a diagnosable double fault, not a triple fault.

## Decision

- Use the `x86_64` crate (0.15.5, `instructions` and `abi_x86_interrupt`
  only) for the IDT, GDT, TSS, and interrupt-frame types, with the nightly
  `abi_x86_interrupt` feature. The hand-written port I/O from M1 stays.
- Install a kernel GDT (code, data, TSS) only because the double-fault handler
  needs an IST stack; IST slot 0 is a dedicated 20 KiB static stack.
- The console is a `spin::Mutex<Option<SerialPort>>`. Normal output locks it.
  Exception and panic output uses `console::force_write_fmt`, which tries the
  lock and otherwise writes through a fresh COM1 handle. Since the driver's
  only state is the port base, the worst case is interleaved output.
- Breakpoint reports and returns. Page fault and double fault are fatal: they
  `panic!` with the fault details so that all fatal errors share one path.
- The panic handler formats `PanicInfo` straight to serial (no allocation),
  guards against a nested panic with an atomic flag, then calls
  `ExitCode::Failure` (host status 35) with `qemu-test`, or halts otherwise.
- QEMU test cases are selected by mutually exclusive `test-*` cargo features,
  each implying `qemu-test`; a compile-time check rejects more than one.

## Consequences

- Fatal-exception messages begin with `KERNEL PANIC at <location>:`, which
  points at the handler rather than the faulting code; the faulting `ip` is in
  the message.
- A panic in any test image exits with status 35 instead of timing out.
- Each test case is a separate image and QEMU boot (~3 s each on the verified
  host).
- No recovery from page faults, and no hardware IRQs, yet.
