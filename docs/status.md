# Axiom status

## Current milestone
M5 — interactive serial shell: complete

## Verified
- `tools/test-serial.sh` before any M5 change — pass, 8/8; M4 prerequisite confirmed on `6145e1f`
- Process note: `BUILD_SPEC.md` asks for a plan revision after each accepted milestone. The post-M4 revision was not done; M5 was implemented as specified in the post-M3 revision (`c66916c`), as requested
- `cargo test --workspace --exclude kernel` — pass; 27 `shell-core` host unit tests cover:
  - **editor:** echo, backspace/DEL, backspace on an empty line, CR/LF/CRLF, empty lines, ignored control and non-ASCII bytes, discarded escape sequences, exactly-full lines, overflow (reported, not executed, persists after backspace, recovers), and repeated lines;
  - **dispatch:** split and dispatch, whole-name matching, `help`/`help <name>`, `echo`, and `clear`;
  - **sessions against a fake console:** banner/prompt order, re-prompt on an empty line, unknown command, overlong line not run, repeated commands, and the per-poll byte budget.
- `tools/test-serial.sh shell` — pass, QEMU status 0, ~4 s. The scripted transcript (`target/test-serial-shell.log`) shows:
  - `Axiom 0.1` then `axiom> `, and exactly 13 prompts;
  - `help` → `help  echo  clear  mem  uptime  reboot`; `echo hello` → `hello`;
  - `echx⌫o fixed` → `fixed`; `echo deletedX<DEL>` → `deleted`;
  - an empty line re-prompts;
  - a 200-character line → `error: line too long (max 128 characters)`, then `echo after` → `after`;
  - `echo crlf\r\n` → one `crlf` and one prompt;
  - `frobnicate` → `unknown command: frobnicate (try 'help')`;
  - `mem` → `memory: 248972 KiB usable in 105 regions, …`; `uptime` → `uptime: 90 ticks (0.900 s)`;
  - `clear` emits `ESC[2J ESC[H`;
  - `reboot` → `rebooting`, and QEMU exits with status 0 through the 8042 reset.
- Mutation checks, each reverted afterwards:
  - editor treats `\r\n` as two Enters → a host unit test fails, and the shell case fails (`expected 13 prompts, found 14`);
  - `reboot` only halts → the shell case fails (`QEMU did not exit within 15s`).
- `cargo clean && cargo build --workspace` then `tools/test-serial.sh` — pass, 9/9 (`boot`, `breakpoint`, `panic`, `page-fault`, `double-fault`, `memory`, `heap-oom`, `timer`, `shell`; ~27 s)
- `tools/test-serial.sh --release` and `tools/test-serial.sh` ×2 more — pass, 9/9 each time
- `tools/run-qemu.sh` driven through stdin — normal image showed `Axiom 0.1`; `echo normal image` → `normal image`; `uptime` → `uptime: 683 ticks (6.830 s)`; `reboot` → QEMU exited, and the script returned 0
- `cargo clippy --workspace --all-targets -- -D warnings` (including `shell-core` tests on the host) — pass
- `cargo clippy --workspace --all-targets --features kernel/<f> -- -D warnings` for all nine test features — pass, no warnings
- `cargo build -p kernel --features test-shell,test-timer` — rejected at compile time (at most one case), as intended
- `cargo fmt --all --check`, `cargo metadata --format-version 1 --no-deps`, `tools/build-image.sh --release` — pass
- Reviewed against `docs/ARCHITECTURE.md` — consistent: §2 allows the early shell to run in the kernel as prototype scaffolding; §7 cooperative kernel tasks

## Changed
- `crates/shell-core/` — new workspace crate (`Cargo.toml`, `src/lib.rs`, `src/editor.rs`, `src/command.rs`, `src/session.rs`): `Console` trait, `LineEditor<N>`, `Command`/`dispatch`/`split`, the built-in `help`/`echo`/`clear`, the `Shell` session, and 27 host unit tests
- `Cargo.toml` — adds `crates/shell-core` to the workspace
- `crates/kernel/Cargo.toml` — depends on `shell-core` (path); `test-shell` feature
- `crates/kernel/src/shell.rs` — new; command table (`help`, `echo`, `clear`, `mem`, `uptime`, `reboot`), `SerialConsole`, `ShellTask` (64 bytes/poll), and `shell::run`
- `crates/kernel/src/main.rs` — normal boot runs `shell::run()`; test images allow dead code crate-wide; the boot memory line uses `MemoryStats`'s `Display`
- `crates/kernel/src/console.rs` — `write_str` and `try_read_byte`
- `crates/kernel/src/arch/x86_64/serial.rs` — `try_read_byte` (data-ready poll)
- `crates/kernel/src/arch/x86_64/mod.rs`, `crates/kernel/src/arch/mod.rs` — `reboot` (8042 reset with a triple-fault fallback)
- `crates/kernel/src/memory.rs` — `Display` for `MemoryStats`
- `crates/kernel/src/task.rs`, `crates/kernel/src/clock.rs` — dead-code allowances narrowed to the items still unused in the normal image
- `crates/kernel/src/qemu_tests.rs` — `shell` case
- `tools/test-serial.sh` — interactive `shell` case over a QEMU `pipe` chardev (FIFO input, file output), per-step timeouts (`AXIOM_STEP_TIMEOUT`), and `grep -a` for transcripts with control characters
- `docs/invariants.md` — I5 covers `reboot`; new console/shell invariants C1–C4
- `docs/adr/0006-interactive-serial-shell.md` — new
- `README.md` — shell usage and commands, the `shell` case, `cargo test`, and layout
- `docs/status.md` — this ledger

## Decisions
- New in-workspace crate `shell-core` (no external dependencies) for host-testable shell logic — [ADR 0006](adr/0006-interactive-serial-shell.md)
- Polled serial input from the shell task, bounded to 64 bytes per poll; no new IRQ, so the interrupt invariants are unchanged — ADR 0006, invariants C1 and C2
- `reboot` resets through the 8042 controller (triple-fault fallback), and `-no-reboot` turns that into QEMU exit status 0; the exit device stays test-only (ADR 0002) — ADR 0006, invariant C4
- Bidirectional test harness through QEMU's `pipe` chardev, driven from bash with no new host tools — ADR 0006
- Additions beyond the spec text: escape sequences are discarded (arrow keys), `help <name>` shows a summary, and unknown commands get a message — ADR 0006
- Test images allow dead code crate-wide, and the normal image keeps the lint strict — ADR 0006

## Known limitations
- Input is polled about 100 times per second; on real hardware, bursts over 16 bytes within one tick could overflow the UART FIFO (QEMU applies flow control). The COM1 IRQ with a ring buffer is the upgrade path
- `reboot`'s triple-fault fallback is untested, because the 8042 reset works on QEMU q35
- No command history or cursor movement; arrow keys are ignored
- `objects` is not implemented (M6)
- Only verified on macOS arm64 with QEMU 11.1.1

## Next milestone
M6 — typed objects and handles, as revised in `docs/BUILD_SPEC.md` after M5; do not start automatically

## History
- M0 — reproducible project scaffold: complete (commit `3f655f5`)
- M1 — serial boot proof: complete (commit `1fb7770`)
- M2 — exception and panic foundation: complete (commit `91aafc1`)
- M3 — memory foundation: complete (commit `efc81cc`); `BUILD_SPEC.md` then revised for M4–M7 (commit `c66916c`)
- M4 — timer and cooperative execution: complete (commit `6145e1f`); no post-M4 plan revision
- M5 — interactive serial shell: complete (commit `4c11799`); `BUILD_SPEC.md` then revised for M4–M5 lessons, tightened M6, and split the old M7 into M7 (ring 3 + syscalls) and M8 (ELF loader)
