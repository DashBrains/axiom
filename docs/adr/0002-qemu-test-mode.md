# ADR 0002: QEMU test mode

- Status: accepted (M1)
- Date: 2026-09-28

## Context

Automated QEMU runs must end deterministically and report success or failure
through QEMU's exit status. Normal boots must stay halted for inspection, and
must not poke QEMU-only I/O ports that could mean something else on real
hardware.

## Decision

- Test behavior is selected at compile time by the kernel's `qemu-test` cargo
  feature (`tools/build-image.sh --test`), producing a separate
  `*-test.img`. The `arch::qemu` module only exists with this feature.
- Test images exit through QEMU's `isa-debug-exit` device at
  `iobase=0xf4,iosize=0x04`. A guest write of `v` gives host status
  `(v << 1) | 1`; `ExitCode::Success = 0x10` gives 33.
- `tools/test-serial.sh` treats status 33 as the only success status, applies
  its own timeout, and checks the serial log written by `-serial file:`.

## Consequences

- QEMU can never report 0 through this device, so harness scripts must map
  33 to success themselves.
- Later test cases (for example, the M2 panic test) need a selection
  mechanism on top of `qemu-test`, such as extra features.
- Normal images contain no QEMU exit code path.
