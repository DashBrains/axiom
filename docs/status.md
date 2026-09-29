# Axiom status

## Current milestone
M1 — serial boot proof: complete

## Verified
- `tools/test-serial.sh` — pass; serial log has exactly one `Axiom: booted` line, and QEMU exited through isa-debug-exit with status 33 in about 3 s with no manual input
- `tools/test-serial.sh` ×5 plus `tools/test-serial.sh --release` — pass; 6/6 consistent
- `AXIOM_TEST_TIMEOUT=1 tools/test-serial.sh` — fails as intended (`QEMU did not exit within 1s`, exit 1)
- `QEMU=false tools/test-serial.sh` — fails as intended (`QEMU exit status 1 (expected 33 ...)`, exit 1)
- `tools/test-serial.sh` with a fake QEMU that exits 33 but writes no banner, or two banners — fails as intended (`found 0` / `found 2`)
- `tools/run-qemu.sh` — pass; normal mode printed one `Axiom: booted` after the bootloader handoff, then stayed halted until killed after 12 s
- `cargo fmt --all --check` — pass
- `cargo clippy --workspace --all-targets -- -D warnings` — pass
- `cargo clippy -p kernel --features qemu-test -- -D warnings` — pass
- `cargo metadata --format-version 1 --no-deps` — pass
- `tools/build-image.sh --release` — pass

## Changed
- `crates/kernel/src/main.rs` — entry point initializes COM1, prints `Axiom: booted`, then halts (normal mode) or exits QEMU with success (`qemu-test`); the panic handler halts
- `crates/kernel/src/arch/mod.rs` — architecture boundary; re-exports only `halt_forever`, `serial`, and (test mode) `qemu`
- `crates/kernel/src/arch/x86_64/mod.rs` — `halt_forever` (`cli; hlt` loop)
- `crates/kernel/src/arch/x86_64/port.rs` — `inb`/`outb`/`outl` port I/O with safety contracts
- `crates/kernel/src/arch/x86_64/serial.rs` — polled, output-only 16550 COM1 writer (38400 8N1, FIFOs on, interrupts off, `\n` → `\r\n`)
- `crates/kernel/src/arch/x86_64/qemu.rs` — isa-debug-exit driver (`qemu-test` feature only)
- `crates/kernel/Cargo.toml` — `qemu-test` feature
- `tools/build-image.sh` — `--test` flag builds `target/axiom-uefi-<profile>-test.img` with `qemu-test`
- `tools/qemu-env.sh` — QEMU/OVMF discovery and common machine arguments, moved out of `run-qemu.sh` so both runners share them
- `tools/run-qemu.sh` — now sources `qemu-env.sh`; behavior unchanged
- `tools/test-serial.sh` — automated serial boot test with timeout, exit-status, and exact-banner-count checks
- `README.md` — boot test, updated checks and layout
- `docs/adr/0002-qemu-test-mode.md` — test-mode and QEMU exit decision
- `docs/status.md` — this ledger

## Decisions
- Test mode is the compile-time `qemu-test` feature, so normal images never write to the QEMU exit port — see [ADR 0002](adr/0002-qemu-test-mode.md)
- Exit status 33 (`ExitCode::Success = 0x10` via isa-debug-exit) is the only success status for `test-serial.sh`, since isa-debug-exit cannot produce status 0 — ADR 0002
- Port I/O uses inline `asm!` instead of the `x86_64` crate, which avoids a new dependency for three instructions
- `SerialPort::com1` is `unsafe`, with an exclusive-ownership contract; no lock or global console yet, because the spec defers locking until concurrency exists
- The `Console` trait is not introduced yet: `try_read_byte` is serial input (M5), and M1 only needs a writer
- The test timeout is a bash watchdog, since macOS has no `timeout(1)`; its default is 60 s and `AXIOM_TEST_TIMEOUT` overrides it
- The serial capture goes to `target/test-serial.log` through `-serial file:` and is kept for inspecting failures
- The panic handler only halts; panic diagnostics and a test-mode failure exit belong to M2

## Known limitations
- A panic in a test image halts instead of exiting, so the test reports it as a timeout rather than a panic (M2 scope)
- No IDT exists; `halt_forever` keeps interrupts disabled, and an NMI would fault (M2 scope)
- The serial writer assumes a 16550-compatible COM1 at `0x3F8`, with no loopback self-test
- Only verified on macOS arm64 with QEMU 11.1.1; Linux OVMF paths are auto-detected but untested

## Next milestone
M2 — exception and panic foundation; do not start automatically

## History
- M0 — reproducible project scaffold: complete (commit `3f655f5`)
