# Axiom status

## Current milestone
M2 — exception and panic foundation: complete

## Verified
- `tools/test-serial.sh boot` before any M2 change — pass; M1 prerequisite confirmed on `1fb7770`
- `tools/test-serial.sh` — pass, 5/5 cases, each ~3 s:
  - `boot` — one `Axiom: booted`, status 33 (the M1 checks, unchanged)
  - `breakpoint` — `EXCEPTION: BREAKPOINT at 0x1000000734f`, then `test breakpoint: returned`; status 33
  - `panic` — `KERNEL PANIC at crates/kernel/src/qemu_tests.rs:27:5: intentional test panic`; status 35
  - `page-fault` — `KERNEL PANIC at …: EXCEPTION: PAGE FAULT accessing 0xdeadbeef000, error PageFaultErrorCode(0x0), …`; status 35
  - `double-fault` — recursive stack overflow reported as `EXCEPTION: DOUBLE FAULT, … sp 0x18000000df0` via the IST stack instead of a triple fault; status 35
- `tools/test-serial.sh` ×3 more, plus `tools/test-serial.sh --release` — pass; all 5 cases each time
- `tools/test-serial.sh` with a fake QEMU that prints only the banner and exits 33 — `boot` passes, while `breakpoint` (missing lines) and `panic` (status 33, missing panic line) fail, exit 1
- `AXIOM_TEST_TIMEOUT=1 tools/test-serial.sh boot` — fails as intended (exit 1); `tools/test-serial.sh bogus` — usage error (exit 2)
- `tools/run-qemu.sh` — pass; normal image printed one `Axiom: booted`, no `KERNEL PANIC`, and stayed halted until killed after 12 s
- `cargo clean && cargo build --workspace` — pass (after the `.cargo/config.toml` fix below)
- `cargo clippy --workspace --all-targets -- -D warnings` — pass
- `cargo clippy --workspace --all-targets --features kernel/<f> -- -D warnings` for `qemu-test`, `test-breakpoint`, `test-panic`, `test-page-fault`, `test-double-fault` — pass, no warnings
- `cargo build -p kernel --features test-panic,test-breakpoint` — rejected at compile time (`enable at most one test-* feature`), as intended
- `cargo fmt --all --check`, `cargo metadata --format-version 1 --no-deps`, `tools/build-image.sh --release` — pass
- No separate host unit-test crate exists yet; there are no workspace unit tests to run

## Changed
- `crates/kernel/Cargo.toml` — adds `x86_64` and `spin` dependencies and the `test-breakpoint`, `test-panic`, `test-page-fault`, `test-double-fault` features (each implies `qemu-test`)
- `crates/kernel/src/main.rs` — boot order is console → GDT/IDT → banner; the allocation-free panic handler prints location and message, guards against nested panics, and exits with failure (test) or halts (normal)
- `crates/kernel/src/console.rs` — new; spin-locked COM1 console, `force_write_fmt` for exception/panic paths, and a `println!` macro
- `crates/kernel/src/qemu_tests.rs` — new; runs the feature-selected test case; compile-time check that at most one case is selected
- `crates/kernel/src/arch/mod.rs` — exports `init`, and `testing` in test cases; `halt_forever` is exported only for normal images
- `crates/kernel/src/arch/x86_64/mod.rs` — `init()` loads GDT/TSS, then IDT
- `crates/kernel/src/arch/x86_64/gdt.rs` — new; kernel code/data segments and a TSS with a 20 KiB double-fault IST stack; reloads CS/SS/DS/ES and the TSS
- `crates/kernel/src/arch/x86_64/interrupts.rs` — new; IDT with breakpoint (report and return), page fault (panic with CR2/error/ip/sp), and double fault (IST 0, panic)
- `crates/kernel/src/arch/x86_64/serial.rs` — `fmt::Write` impl and `com1_emergency()`; safety contracts restated for shared use
- `crates/kernel/src/arch/x86_64/qemu.rs` — adds `ExitCode::Failure` (status 35)
- `crates/kernel/src/arch/x86_64/testing.rs` — new; `int3`, an unmapped read (inline asm), and stack overflow, each compiled only for its test case
- `.cargo/config.toml` — new; nightly `feature-unification = "package"` so host-only features (`bitflags/std`) do not leak into the kernel
- `tools/build-image.sh` — `--test-case NAME` builds `target/axiom-uefi-<profile>-test-NAME.img` with `test-NAME`
- `tools/test-serial.sh` — now a case runner (`boot`, `breakpoint`, `panic`, `page-fault`, `double-fault`; all by default) with per-case status and line checks; logs moved to `target/test-serial-CASE.log`
- `Cargo.lock` — new locked dependencies
- `README.md` — test cases, checks, and layout
- `docs/adr/0001-uefi-image-workflow.md` — M2 update on per-package feature resolution
- `docs/adr/0003-exception-and-panic-path.md` — new; exception, console, and panic design
- `docs/status.md` — this ledger

## Decisions
- New dependency `x86_64 =0.15.5` (`instructions`, `abi_x86_interrupt`; default `nightly` set off) — IDT, GDT, TSS, and interrupt-frame types instead of hand-encoding descriptors — [ADR 0003](adr/0003-exception-and-panic-path.md)
- New dependency `spin =0.12.3` (`spin_mutex`, `once`) — console lock and one-time IDT/GDT/TSS initialization without `static mut` tables — ADR 0003
- Transitive dependencies added: `bit_field 0.10.3`, `volatile 0.4.6`, `rustversion 1.0.23`, and `bitflags 2.13.2` (already in the lock for the host)
- A GDT/TSS is installed, because the double-fault handler needs an IST stack to survive kernel stack overflow — ADR 0003
- Page fault and double fault are fatal and go through `panic!`, so all fatal paths share one reporter and one exit — ADR 0003
- Exception and panic output never waits for the console lock (`force_write_fmt`); at worst, output interleaves — ADR 0003
- Test cases are mutually exclusive `test-*` features, and each case boots its own image — ADR 0003
- Per-package feature unification (nightly Cargo) fixes the host → kernel feature leak that the new shared dependency exposed — [ADR 0001 update](adr/0001-uefi-image-workflow.md)

## Known limitations
- No recovery from page faults; any page fault halts (normal) or exits 35 (test)
- Panic reports from exception handlers show the handler's source location; the faulting instruction appears only as `ip`
- Hardware IRQs are not configured, and interrupts remain disabled (`halt_forever` uses `cli; hlt`)
- The page-fault test relies on `0xdeadbeef000` staying unmapped in the bootloader's page tables; confirmed by the not-present error code (`0x0`)
- The double-fault test relies on the bootloader's guard page below the kernel stack
- The build now depends on two unstable Cargo features (`per-package-target`, `feature-unification`) on the pinned nightly
- Only verified on macOS arm64 with QEMU 11.1.1

## Next milestone
M3 — memory foundation; do not start automatically

## History
- M0 — reproducible project scaffold: complete (commit `3f655f5`)
- M1 — serial boot proof: complete (commit `1fb7770`)
