# Axiom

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
the serial port on your terminal. The kernel prints `Axiom: booted` and then
halts; quit QEMU with `Ctrl-A` then `X`.

Options:

- `tools/run-qemu.sh --release` for an optimized kernel.
- `tools/run-qemu.sh -- <qemu args>` to pass extra arguments to QEMU.
- `OVMF_CODE=/path/to/OVMF_CODE.fd` to override firmware detection.
- `tools/build-image.sh [--release] [--test]` builds the image without booting
  it; `--test` enables the kernel's `qemu-test` feature.

## Automated boot test

```sh
tools/test-serial.sh
```

Builds a test-mode image (`target/axiom-uefi-debug-test.img`), boots it with
QEMU's `isa-debug-exit` device, and requires exactly one `Axiom: booted`
serial line followed by a deterministic QEMU exit (host status 33). It fails
on timeout (`AXIOM_TEST_TIMEOUT`, default 60 s), any other QEMU status, or a
missing or repeated banner. The serial log is kept at `target/test-serial.log`.

## Checks

```sh
cargo fmt --all --check
cargo clippy --workspace --all-targets -- -D warnings
cargo metadata --format-version 1 --no-deps > /dev/null
cargo clippy -p kernel --features qemu-test -- -D warnings
tools/test-serial.sh
```

## Layout

```text
Cargo.toml              workspace manifest
rust-toolchain.toml     pinned nightly toolchain
crates/kernel/          no_std kernel binary (always built for x86_64-unknown-none)
crates/boot-image/      host tool: kernel ELF -> UEFI disk image
tools/build-image.sh    build kernel and image
tools/run-qemu.sh       build and boot in QEMU
tools/test-serial.sh    automated serial boot test
tools/qemu-env.sh       shared QEMU/firmware discovery (sourced)
docs/                   spec, status ledger, ADRs
```
