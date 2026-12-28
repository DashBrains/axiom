# ADR 0006: Interactive serial shell

- Status: accepted (M5)
- Date: 2026-09-29

## Context

M5 needs serial input, a bounded line editor, a command shell run as a
cooperative task, `help`/`echo`/`clear`/`mem`/`uptime`/`reboot`, and an
automated session test. So far, the test harness only captured output. The
QEMU exit device exists only in test images (ADR 0002), and the kernel crate
cannot run host tests (ADR 0001).

## Decision

- **`shell-core` crate:** a new `no_std`, allocation-free library that holds
  the hardware-independent logic:
  - the spec's `Console` trait (`write_str`, `try_read_byte`);
  - `LineEditor<N>`;
  - the `Command<C>` table with `dispatch`/`split`;
  - the built-in `help`, `echo`, and `clear`;
  - the `Shell` session (banner, prompt, errors).

  It is covered by host unit tests with a fake console. It has no
  dependencies.
- **Input:** polled. The shell task drains COM1's data-ready bit, at most 64
  bytes per poll, under the console lock. No new IRQ is routed, so interrupt
  invariants I1–I6 are unchanged.
- **Editor rules:**
  - 128 characters; printable ASCII is echoed;
  - backspace/DEL erase with `\b \b`;
  - `\r`, `\n`, or `\r\n` is one Enter;
  - ANSI `ESC [ … final`, `ESC O x`, and `ESC x` sequences are discarded, so
    arrow keys don't insert text;
  - other bytes are ignored;
  - overflowing input is dropped, and the line is reported with
    `error: line too long (max 128 characters)` instead of running.
- **Commands:** a static table in the kernel's `shell.rs`.
  - `help` lists names in table order; `help <name>` shows a summary.
  - Unknown names print `unknown command: <name> (try 'help')`.
  - `mem` prints `memory::stats()` through its `Display` implementation, which
    is shared with the boot summary.
  - `uptime` prints ticks and seconds from `clock::uptime()`.
- **Banner:** the shell prints `Axiom 0.1` before its first prompt, and
  `Axiom: booted` stays the boot marker.
- **`reboot`:** `arch::reboot` disables interrupts, pulses the 8042 reset line
  (port `0x64` ← `0xFE`), and falls back to a triple fault through an empty
  IDT. Both runners pass `-no-reboot`, so QEMU exits with status 0. The QEMU
  exit device remains test-only.
- **Test harness:** the `shell` case uses QEMU's `pipe` chardev. Input goes
  through a FIFO (opened read-write by bash so it never blocks), and output
  goes to a regular file the script polls with `grep`.
  - Each line is sent only after the previous prompt appears.
  - Every step has its own timeout (`AXIOM_STEP_TIMEOUT`).
  - The transcript becomes the case log.
  - It needs no host tools beyond bash 3.2, `mkfifo`, `grep`, and `sleep`.
- **Dead-code checking:** test images allow dead code crate-wide, since each
  runs one case, and the normal image keeps the lint strict.

## Consequences

- Input is serviced about 100 times per second, 64 bytes at a time (up to
  about 6.4 KB/s). Under QEMU, the UART applies flow control, so no bytes are
  lost. On real hardware, bursts longer than the 16-byte FIFO within one tick
  could overflow it. The COM1 IRQ with a ring buffer is the upgrade path.
- The triple-fault fallback in `reboot` is not exercised by tests, because the
  8042 reset works under QEMU q35.
- Sending input before the first prompt is unsafe, because COM1
  initialization clears the UART FIFOs; the harness always waits.
