# Axiom status

## Current milestone
M8 — validated static ELF program: complete

## Verified
- **Prerequisites** (on `4122abf`, before any M8 change): `docs/status.md` recorded M7 complete; `tools/ci.sh all` exit 0 (56 host tests, 11/11 QEMU cases, including every M7 user/fault case).
- **Process note:** `BUILD_SPEC.md` asks for a plan revision after each accepted milestone. The post-M7 revision was not done; M8 was implemented as currently specified, as requested.
- **`user-hello` build:** `cargo build -p user-hello`; `llvm-readobj` shows:
  - `Type: Executable`, `EM_X86_64`, entry `0x8010000090`;
  - three `PT_LOAD`s on separate pages: R+X at `0x8010000000`, R at `…1000`, R+W at `…2000`;
  - otherwise only `PT_GNU_RELRO` and `PT_GNU_STACK`; no `PT_INTERP` or `PT_DYNAMIC`;
  - 14,832 bytes.
- `cargo test --workspace --exclude kernel` — pass, 80 host tests: `abi` 10, `elf-check` 24 (new), `handle-table` 19, `shell-core` 27. The `elf-check` tests cover:
  - **Accepted:** a valid 3-segment image (permissions and BSS pages); ignored non-load headers; a segment ending exactly at the window end.
  - **Header:** truncated header; bad magic, class, endianness, and version (both version fields); `ET_DYN`; `EM_386`; bad `e_phentsize`; program header count 0 and 17.
  - **Program header table:** partly past the end, starting at the end, and an overflowing offset.
  - **Segment types:** `PT_DYNAMIC`, `PT_INTERP`, `PT_SHLIB`, and `PT_TLS` rejected; more than 8 loadable segments; no loadable segments.
  - **Sizes and ranges:** empty segment; `filesz > memsz`; file range past the end; file-offset overflow; address overflow.
  - **Placement:** below the window, above it, in the kernel half, in low memory, and straddling its end; touching the reserved stack/guard range; misaligned `p_offset`/`p_vaddr`.
  - **Permissions and overlap:** W+X; byte overlap; page sharing without byte overlap; BSS running into the next segment's page.
  - **Entry point:** outside every segment, in a R or R+W segment, and one byte past the R+X segment (plus the last valid byte).
  - **Page budget:** exceeded, and exactly met.
- `tools/test-serial.sh elf` — pass (33): `test elf: ok, 14832 byte image, 3 segments mapped W^X, entry 0x8010000090, exited 42 twice, kernel responsive`. Nothing is mapped before loading; after loading, every page's hardware-level access matches its segment (R+X, R, R+W+NX); teardown unmaps.
- `tools/test-serial.sh elf-malformed` — pass (33): six corrupted copies of the real image are rejected with the exact validator error, and nothing is mapped: `BadMagic`, `ProgramHeadersOutOfBounds` (truncated), `WritableAndExecutable`, `OutsideWindow`, `EntryNotExecutable`, `NotExecutable` (`ET_DYN`). The valid image still runs afterwards.
- `tools/test-serial.sh shell` — pass (0): `usermode` now loads the ramdisk ELF, prints `hello from user mode`, then `usermode: exited with 42`. `user` and `user-negative` (M7) still pass with the embedded test programs, which are now compiled into test kernels only.
- **Mutation checks** (each reverted; everything passes again):
  - validator accepting W+X → 1 `elf-check` test fails, and `elf-malformed` fails (status 35);
  - loader mapping read-only segments writable → the `elf` case fails.
- `cargo clean` then `tools/ci.sh all` — exit 0: fmt, metadata, 14 clippy runs with `-D warnings` (the workspace plus all 13 kernel test features), 80 host tests, the release image, and 13/13 QEMU cases. `tools/test-serial.sh --release` — 13/13.
- `tools/run-qemu.sh` driven through stdin (normal image) — `help`; `usermode` ×2 (each `hello from user mode`, exit 42); `objects` (3/64); `mem` (73 → 84 frames after one run); `echo`; `reboot`. No panic or exception.
- **Ubuntu 24.04 container matching the CI runner** (QEMU 8.2.2, Ubuntu OVMF), `tools/ci.sh all`: `ci.sh exit=0`. All checks, 80 host tests, and 13/13 QEMU cases pass; the Linux-built image is also 14,832 bytes and loads the same way, and `24 checks passed` / `6 malformed images rejected`.
- **Reviewed against `docs/ARCHITECTURE.md`:** §8 (W^X by default; untrusted input validated before use), §9 (native programs use the native ABI only; `user-hello` depends only on `abi`), §15 (least authority: the program receives only a WRITE console handle). There are no conflicts.

## Changed
- `crates/user-hello/` — new crate (`Cargo.toml`, `build.rs`, `link.ld`, `src/main.rs`): a static `ET_EXEC` at `0x80_1000_0000` that writes through `int 0x80` and exits 42
- `crates/elf-check/` — new crate (`Cargo.toml`, `src/lib.rs`, `src/tests.rs`): policy-driven validation returning a `LoadPlan`, plus 24 host tests
- `Cargo.toml`, `Cargo.lock` — add both crates to the workspace
- `crates/boot-image/src/main.rs` — optional `--ramdisk <file>`
- `tools/build-image.sh` — builds `user-hello` (same profile) before the kernel and ships it as the ramdisk
- `crates/kernel/Cargo.toml` — depends on `elf-check`; `test-elf` and `test-elf-malformed` features
- `crates/kernel/src/loader.rs` — new; ramdisk recording, the load policy, validate-then-map loading (BSS zero-fill), and `run_ramdisk_program`/`run_image`
- `crates/kernel/src/usermode.rs` — `UserContext::empty`, `map_page`, `map_stack`, `run_at`, and `STACK_REGION`; up to 64 pages per context; the embedded-program paths are test-only
- `crates/kernel/src/arch/x86_64/paging.rs` — `UserPage::ReadOnly` (R, no-execute)
- `crates/kernel/src/arch/x86_64/ring3.rs` — the embedded test programs are compiled into test kernels only
- `crates/kernel/src/main.rs` — `loader::init` at boot
- `crates/kernel/src/shell.rs` — `usermode` runs the ramdisk ELF
- `crates/kernel/src/qemu_tests.rs`, `crates/kernel/src/qemu_tests/elf.rs`, `crates/kernel/src/qemu_tests/elf_malformed.rs` — new cases
- `tools/test-serial.sh` — `elf` and `elf-malformed` cases; the shell session expects the ELF output
- `docs/adr/0010-static-elf-loading.md` — new
- `docs/invariants.md` — U2 updated (read-only pages); U10–U12 new
- `README.md` — `usermode`, new test cases, and layout
- `docs/status.md` — this ledger

## Decisions
- **`user-hello` build:** PIC codegen plus `--no-pie` and a linker script, set by its own `build.rs` for this binary only, producing a static `ET_EXEC` in the user window; the kernel stays a static PIE — [ADR 0010](adr/0010-static-elf-loading.md).
- **Entry convention:** a WRITE-only console handle in `rdi`; the program exits 42 on success — ADR 0010.
- **Delivery:** the bootloader ramdisk, built by `tools/build-image.sh` before the kernel; no nested cargo and no `-Z bindeps` — ADR 0010, invariant U10.
- **Validation:** the policy-driven, host-tested `elf-check` crate (window, reserved stack and guard, 48-page budget, 8 segments, 16 headers). `PT_INTERP`, `PT_DYNAMIC`, `PT_SHLIB`, and `PT_TLS` are rejected; other non-load headers are ignored — ADR 0010.
- **Loading:** validate first, then map. Segment permissions become page kinds, with a new read-only kind. BSS is the zero-filled remainder — invariants U11 and U12.
- **Embedded programs:** the M7 test programs are compiled into test kernels only; the normal image's `usermode` runs the ELF.
- **Dependencies:** none external (two in-workspace crates).

## Known limitations
- **One program per image:** there is one ELF, as the ramdisk; multiple programs arrive with M12's initramfs.
- **No relocations:** only fully linked `ET_EXEC` images load; PIE is rejected.
- **RELRO:** `PT_GNU_RELRO` is ignored, so relocated-read-only data stays writable (harmless with no dynamic relocations).
- **Leaked frames:** each run uses 7 frames that are never reclaimed (plus page tables the first time) until M9.
- **Carried over from M7:** a shared address space, one context at a time, and no preemption.
- **GitHub CI:** hasn't run this work yet (not pushed).

## Next milestone
M9 — process and address-space objects, as revised in `docs/BUILD_SPEC.md` after M8 (per-process page tables, frames-in-use accounting, frame return on unmap); not started.

## History
- M0 — reproducible project scaffold: complete (commit `3f655f5`)
- M1 — serial boot proof: complete (commit `1fb7770`)
- M2 — exception and panic foundation: complete (commit `91aafc1`)
- M3 — memory foundation: complete (commit `efc81cc`); `BUILD_SPEC.md` then revised for M4–M7 (commit `c66916c`)
- M4 — timer and cooperative execution: complete (commit `6145e1f`); no post-M4 plan revision
- M5 — interactive serial shell: complete (commit `4c11799`); `BUILD_SPEC.md` then revised, splitting the old M7 into M7 and M8 (commit `f487393`)
- M6 — typed objects and handles: complete (commit `a9415ac`); Axiom 0.1 reached; `BUILD_SPEC.md` then revised for the post-0.1 horizon (M7, M8)
- After 0.1: CI and tag-driven releases added (`tools/ci.sh`, `.github/workflows/`, [ADR 0008](adr/0008-ci-and-releases.md)). `tools/ci.sh all` verified on macOS (checks) and in an Ubuntu 24.04 container matching the CI runner (all checks, and QEMU 8.2.2 with Ubuntu OVMF, 9/9 cases)
- `v0.1.0` tagged (annotated) on `9f7168e` and pushed, which triggers the release workflow
- `BUILD_SPEC.md` replaced by the post-0.1 roadmap (M7–M23, release horizons 0.2–0.4), with the 0.1 plan archived at `docs/archive/BUILD_SPEC-0.1.0.md`
- M7 — ring 3 and validated syscall boundary: complete (commit `4122abf`); no post-M7 plan revision
- M8 — validated static ELF program: complete (commit `e92a6ef`); `BUILD_SPEC.md` then revised for M7–M8 lessons (M9, M10, M12 tightened)
