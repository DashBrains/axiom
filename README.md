# Axiom

[![CI](https://github.com/DashBrains/axiom/actions/workflows/ci.yml/badge.svg?branch=main)](https://github.com/DashBrains/axiom/actions/workflows/ci.yml)

A small, bootable Rust operating-system prototype for x86_64 UEFI, run under
QEMU with a serial console. See [`docs/BUILD_SPEC.md`](docs/BUILD_SPEC.md) for
the build brief and [`docs/status.md`](docs/status.md) for milestone progress.

## Host prerequisites

| Tool | Version verified | Notes |
|---|---|---|
| rustup | 1.29.1 | Installs the pinned toolchain automatically from `rust-toolchain.toml` |
| Rust toolchain | `nightly-2026-09-27` (rustc 1.101.0-nightly 75a75c3e0 2026-09-26, cargo 1.101.0-nightly 3d7cf6e93 2026-09-25) | Components: `rust-src`, `llvm-tools-preview`, `rustfmt`, `clippy`; target: `x86_64-unknown-none` |
| QEMU | 11.1.1 (`qemu-system-x86_64`) | macOS: `brew install qemu`; Debian/Ubuntu: `apt install qemu-system-x86` |
| x86_64 UEFI firmware | edk2 `edk2-x86_64-code.fd` bundled with QEMU 11.1.1 | Linux: `apt install ovmf`; or point `OVMF_CODE` at any OVMF code image |
| bash | 3.2+ | For `tools/*.sh` |

Network access is needed on the first build: the `bootloader` crate's build
script fetches and compiles the UEFI bootloader stage from crates.io.

Verified host: macOS (Apple silicon, Darwin 27.2.0). The run script also looks
for firmware at common Linux OVMF paths.

## Build and run

```sh
tools/run-qemu.sh
```

This builds the kernel for `x86_64-unknown-none`, wraps it into a UEFI disk
image at `target/axiom-uefi-debug.img`, and boots it headless in QEMU with
the serial port on your terminal. The kernel prints `Axiom: booted` and a
memory summary, starts the 100 Hz timer, and runs the serial shell:

```text
Axiom 0.1
axiom> help
help  echo  clear  mem  uptime  objects  usermode  reboot
axiom> echo hello
hello
axiom>
```

| Command | Behavior |
|---|---|
| `help [command]` | List commands, or describe one |
| `echo <text>` | Print text |
| `clear` | Clear the terminal (ANSI) |
| `mem` | Physical memory statistics (frames in use, free list, user pages, address spaces) and heap usage |
| `uptime` | Timer ticks and seconds since the timer started |
| `objects` | Kernel handle-table statistics (slots in use, count per kind) and live objects |
| `usermode` | Spawn the ramdisk program (`user-hello`, a static ELF) as a process in its own address space and start it (`usermode: started`); the shell stays responsive while it runs under the preemptive scheduler. It prints `hello from user mode` through the `int 0x80` syscall and exits with 42; the shell then reports `usermode: exited with 42` and destroys it. One child at a time |
| `reboot` | Reset the machine; QEMU exits because it runs with `-no-reboot` |

Lines hold up to 128 characters; backspace and DEL edit, and arrow keys are
ignored. Quit QEMU with `reboot`, or with `Ctrl-A` then `X`.

Options:

- `tools/run-qemu.sh --release` for an optimized kernel.
- `tools/run-qemu.sh -- <qemu args>` to pass extra arguments to QEMU.
- `OVMF_CODE=/path/to/OVMF_CODE.fd` to override firmware detection.
- `tools/build-image.sh [--release] [--test] [--test-case NAME]` builds the
  image without booting it; `--test` enables the kernel's `qemu-test`
  feature, and `--test-case NAME` enables `test-NAME`.

## Automated QEMU tests

```sh
tools/test-serial.sh              # all cases
tools/test-serial.sh boot panic   # selected cases
```

Each case builds its own test-mode image (`target/axiom-uefi-debug-test*.img`),
boots it with QEMU's `isa-debug-exit` device, and checks the serial log
(`target/test-serial-CASE.log`) and QEMU's exit status:

| Case | Expected serial output | QEMU status |
|---|---|---|
| `boot` | exactly one `Axiom: booted` | 33 (success) |
| `breakpoint` | `EXCEPTION: BREAKPOINT at 0x…`, then `test breakpoint: returned` | 33 |
| `panic` | `KERNEL PANIC at …: intentional test panic` | 35 (failure exit) |
| `page-fault` | `KERNEL PANIC at …: EXCEPTION: PAGE FAULT accessing 0xdeadbeef000, …` | 35 |
| `double-fault` | `KERNEL PANIC at …: EXCEPTION: DOUBLE FAULT, …` (stack overflow) | 35 |
| `memory` | `Axiom: memory …`, `test memory: heap ok, …`, `test memory: frames ok, …` | 33 |
| `heap-oom` | `KERNEL PANIC …: memory allocation of N bytes failed` | 35 |
| `timer` | `test timer: N ticks (… ms at 100 Hz), tasks polled A and B times in R rounds, …` | 33 |
| `shell` | Scripted session: `help`, `echo`, backspace/DEL edits, empty line, overlong line, CRLF, unknown command, `mem`, `uptime`, `objects`, `usermode`, `clear`, then `reboot` | 0 (reset) |
| `user` | A ring-3 program writes through `int 0x80` and exits 7; timer ticks are taken in ring 3; the kernel stays responsive | 33 |
| `elf` | The ramdisk ELF is validated, mapped W^X (checked page by page), run twice (exit 42), and the kernel stays responsive | 33 |
| `elf-malformed` | Six corrupted copies of the real image (bad magic, truncated headers, W+X, outside the window, non-executable entry, `ET_DYN`) are rejected before anything is mapped | 33 |
| `process` | 50 spawn/wait/destroy cycles (clean exit, fault, rejected image) leave frames in use, user pages, address spaces, objects, handles, and ring-0 stacks at baseline; shared kernel half, separate user frames, stale handles and ids, spawn rights | 33 |
| `handles` | `duplicate` (subset, no escalation, needs `DUPLICATE`, unknown bits), `close` (then double close and write fail), and `yield` from ring 3; references back to baseline | 33 |
| `sched` | A spinning program does not freeze the kernel (a kernel task keeps being polled, the ELF program runs beside it); two spinners are both charged ticks and both finish; a sleeper beside a spinner is switched in at most 3 times; `read` validation; SSE → #UD and x87 → #NM contained; kills of runnable and blocked threads and every exit return counts to baseline | 33 |
| `input` | Interactive: a thread blocked in `read` has 0 switch-ins over 20 quiet ticks, then receives `xyz\n` (`got: xyz`, exit 4) while the shell runs beside it and leaves the input alone; the shell then runs `echo shell` and `reboot` | 0 (reset) |
| `fs` | Through a ring-3 syscall proxy holding a delegated root directory: `mkdir`, create, 9,000 bytes written in 1,000-byte writes across page and block boundaries, seek and identical read-back, truncate down and up, a zero-filled hole, `readdir` in name order, append, shared offsets between duplicates, rename, unlink while open, and close; each open-file description is reclaimed with its last handle, and counts return to baseline | 33 |
| `fs-negative` | 67 checks: rights (read-only directory and file handles, reduced duplicates, no `ADMIN`), kind misuse (`WrongKind`, `NotDirectory`, `IsDirectory`, `NotEmpty`, `AlreadyExists`), invalid paths (NUL, bad UTF-8, control characters, `..` escape, too long or deep) and pointers, and exhaustion of directory entries, nodes, file size, the data budget, and the handle table, each leaving the tree unchanged | 33 |
| `user-negative` | 24 checks: bad buffers, lengths, handles (stale, wrong kind, read-only, undelegated kernel values), unknown syscall, and contained #UD, #GP, #DE, #SS, and #PF (unmapped, kernel page, W^X, NX, guard) | 33 |

The `shell` and `input` cases drive the guest over a FIFO. The shell case
sends each line only after the previous `axiom> ` prompt appears, and waits
for the asynchronous `usermode: exited` report and the prompt after it; the
input case sends its line once the guest reports its reader blocked
(`AXIOM_STEP_TIMEOUT`, default 30 s per step). Both check the full
transcript.

Every case also requires exactly one boot banner. A case fails on timeout
(`AXIOM_TEST_TIMEOUT`, default 60 s per case), an unexpected status, or
missing output; the script prints the serial log of each failed case.

## Checks

```sh
tools/ci.sh           # everything below, exactly as CI runs it
tools/ci.sh checks    # without QEMU
tools/ci.sh qemu      # QEMU cases only
```

`tools/ci.sh checks` runs `cargo fmt --all --check`, `cargo metadata`, and
`cargo clippy --workspace --all-targets -- -D warnings`. It repeats clippy for
every `qemu-test`/`test-*` kernel feature (read from
`crates/kernel/Cargo.toml`), then runs `cargo test --workspace --exclude
kernel` and `tools/build-image.sh --release`. `tools/ci.sh qemu` runs
`tools/test-serial.sh`.

## Continuous integration and releases

- **CI** (`.github/workflows/ci.yml`) runs on pushes to `main`, pull
  requests, and manual dispatch. Both jobs run on Ubuntu 24.04:
  `tools/ci.sh checks`, and `tools/ci.sh qemu` with the distribution's
  `qemu-system-x86` and `ovmf` packages. When a QEMU case fails, its serial
  log is uploaded as the `serial-logs` artifact.
- **Releases** (`.github/workflows/release.yml`) run when a `vX.Y.Z` tag is
  pushed. The workflow checks that the tag matches the workspace version and
  that `docs/releases/vX.Y.Z.md` exists, runs `tools/ci.sh all` and the
  release-build QEMU cases, and then publishes a GitHub release with the
  UEFI image and `SHA256SUMS`.

To cut a release, bump `version` in `Cargo.toml` if needed and add
`docs/releases/vX.Y.Z.md`. Push `main`, wait for CI to pass, then push the
tag with `git tag -a vX.Y.Z -m "Axiom X.Y.Z"` and `git push origin vX.Y.Z`.

## Layout

```text
Cargo.toml              workspace manifest
rust-toolchain.toml     pinned nightly toolchain
.cargo/config.toml      per-package feature resolution (see ADR 0001)
crates/kernel/          no_std kernel binary (always built for x86_64-unknown-none)
crates/boot-image/      host tool: kernel ELF -> UEFI disk image
crates/shell-core/      no_std line editor, command dispatch, shell session (host-tested)
crates/abi/             no_std shared types: Handle, Rights, ObjectKind, AxiomError (host-tested)
crates/handle-table/    no_std bounded handle table with generation/kind/rights checks (host-tested)
crates/elf-check/       no_std validation of static ELF64 x86_64 executables (host-tested)
crates/object-arena/    no_std reference-counted object arena with generation-checked ids (host-tested)
crates/vfs/             no_std VFS protocol, path normalization, and bounded RAM file system (host-tested)
crates/user-hello/      ring-3 hello program, static ET_EXEC in the user window, shipped as the ramdisk
tools/build-image.sh    build user-hello, the kernel, and the image (user-hello as ramdisk)
tools/run-qemu.sh       build and boot in QEMU
tools/test-serial.sh    automated QEMU test cases
tools/qemu-env.sh       shared QEMU/firmware discovery (sourced)
tools/ci.sh             every required check, as run by CI
.github/workflows/      CI and tag-driven release workflows
docs/                   spec, status ledger, invariants, ADRs, release notes
```
