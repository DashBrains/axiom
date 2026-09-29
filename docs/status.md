# Axiom status

## Current milestone
M0 — reproducible project scaffold: complete

## Verified
- `rustup show active-toolchain` — pass; `nightly-2026-09-27` selected by `rust-toolchain.toml`
- `cargo fmt --all --check` — pass; no formatting changes
- `cargo metadata --format-version 1 --no-deps` — pass; workspace members `kernel`, `boot-image`
- `cargo clippy --workspace --all-targets -- -D warnings` — pass; kernel checked for `x86_64-unknown-none`, `boot-image` for the host
- `cargo build --workspace` — pass; also builds the `bootloader` UEFI stage (`bootloader-x86_64-uefi.efi`)
- `tools/build-image.sh` and `tools/build-image.sh --release` — pass; wrote `target/axiom-uefi-{debug,release}.img` (2.1 MiB each)
- `tools/run-qemu.sh` — pass; QEMU 11.1.1 launched headless with edk2 firmware, serial showed `BdsDxe: starting Boot0001`, `UEFI bootloader started`, and `Jumping to kernel entry point`; the placeholder kernel then spins until QEMU is killed (stopped after 20 s)
- `cargo test -p test-support` — not run; crate intentionally not created in M0

## Changed
- `Cargo.toml` — workspace-only manifest (resolver 3, edition 2024, shared package metadata)
- `Cargo.lock` — locked dependency graph
- `rust-toolchain.toml` — pins `nightly-2026-09-27` with `rust-src`, `llvm-tools-preview`, `rustfmt`, `clippy`, and the `x86_64-unknown-none` target
- `crates/kernel/Cargo.toml` — `no_std` kernel binary forced to `x86_64-unknown-none`; depends on `bootloader_api =0.11.17`
- `crates/kernel/src/main.rs` — minimal `bootloader_api` entry point and panic handler that spin; exists only so an image can be built and booted
- `crates/boot-image/Cargo.toml`, `crates/boot-image/src/main.rs` — host tool wrapping the kernel ELF into a UEFI disk image (`bootloader =0.11.17`, UEFI feature only)
- `tools/build-image.sh` — builds the kernel and the UEFI image; prints the image path
- `tools/run-qemu.sh` — the documented build-and-run command; headless QEMU, serial on stdio, OVMF auto-detection or `OVMF_CODE` override
- `README.md` — host prerequisites with exact versions, one run command, checks, and layout
- `docs/adr/0001-uefi-image-workflow.md` — image workflow decision
- `docs/status.md` — this ledger

## Decisions
- UEFI image through `bootloader`/`bootloader_api` 0.11.17 (exact pins), UEFI only, with no BIOS image — see [ADR 0001](adr/0001-uefi-image-workflow.md)
- Kernel uses `forced-target = "x86_64-unknown-none"` instead of `-Z bindeps` or `.cargo/config.toml`, so the root stays workspace-only and `cargo clippy --workspace` works for mixed host/bare-metal crates — ADR 0001
- A host `boot-image` crate plus shell scripts builds the image, instead of a build-script-driven image, so each step is visible and reproducible
- `-nographic` QEMU with serial and monitor muxed on stdio (quit with `Ctrl-A X`); OVMF code only as read-only pflash, with no persistent vars store
- Created only the directories current code needs: no `abi`, `protocol`, `test-support`, `.cargo/config.toml`, `architecture.md`, or `invariants.md` yet
- Host QEMU installed via Homebrew (`brew install qemu`), which also provides the edk2 firmware

## Known limitations
- The kernel prints nothing and spins; `tools/run-qemu.sh` never exits on its own (quit with `Ctrl-A X`). Serial output and deterministic exit belong to M1.
- No automated QEMU test yet; the M0 launch was checked by hand with a 20 s capture.
- Only verified on macOS arm64; Linux OVMF paths are auto-detected but untested.
- The `.gitignore` change in the working tree (JetBrains/Junie entries) came from outside this session and is not part of M0.

## Next milestone
M1 — serial boot proof; do not start automatically
