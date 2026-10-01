# Axiom status

## Current milestone
M12 — initramfs userland and user-space shell: complete

## Verified
- **Prerequisites** (on `4518a7c`): `docs/status.md` recorded M11 complete (commit `0527fad`). Its `fs` and `fs-negative` cases and the `vfs` host tests passed on that tree, both on macOS and in the Ubuntu 24.04 container. The only commit since is the docs-only spec revision.
- `cargo test --workspace --exclude kernel` — pass, 135 host tests: `abi` 17 (3 new), `elf-check` 24, `handle-table` 21, `initramfs` 8 (new), `mkinitramfs` 3 (new), `object-arena` 8, `shell-core` 32 (5 new), `vfs` 22.
  - **`initramfs`:** round trip in name order; deterministic builds regardless of input order; builder refuses bad names, duplicates, oversized files, and too many entries; parser rejects every corrupted header and entry field, non-canonical offsets, out-of-bounds data, non-zero padding, truncation, and trailing bytes; every single-byte corruption of an archive (3 flip patterns) is either rejected or still in bounds.
  - **`mkinitramfs`:** refuses non-ELF files; packs an empty set; its policy matches the kernel layout.
  - **`abi`:** `SPAWN`/`WAIT` numbers (17, 18) and `InvalidImage` (15) frozen; `Grant` and `ExitStatus` records round-trip and reject unknown bits, bad kinds, and reserved bits.
  - **`shell-core`:** a command can quit (no further prompt or input); unknown names go to a fallback before "unknown command"; a poll stops after each line.
- `tools/test-serial.sh spawn` — pass (33), 45 checks, from a ring-3 syscall proxy acting as a user parent:
  - **programs:** `hello` exits 42; `crash` faults with vector 14; `mkdir` and `write` use their arguments (the file holds `spawned text\n`); `cat` of a missing file exits 1, and without a directory handle is a usage error (2); a 256-byte argument string is accepted;
  - **grants:** `wait` reports the exit, twice; the child holds exactly the granted handles and rights, in register order; the process handle cannot be duplicated, and is invalid once closed; granting more rights than held, a handle without `DUPLICATE`, or an invalid handle is refused; `write` given a read-only directory exits 1 and creates nothing;
  - **cycles:** 30 spawn/wait/close cycles (`hello`, `crash`, `ls /bin`), then `sh` running a 10 × `hello` + `crash` script from the input ring, each leave counts (including file-system usage) at baseline;
  - **refusals:** 5 grants, 257 bytes of arguments, unmapped and kernel-half pointers, unknown rights bits, a directory or console as the program, a file without `READ`, and `wait` on a console are refused; text, bad-magic, truncated, and oversized files are `InvalidImage`; counts unchanged;
  - **lifetimes:** closing the handle of an `sh` blocked in `read` kills it and releases its console claim; the proxy plus 7 `sh` children use all 8 ring-0 stacks, and the next spawn is `OutOfMemory`; dropping the proxy kills all 7, back to baseline;
  - **foreground input:** the kernel shell task given `usermode sh`, `hello`, and `exit` all at once leaves the last two lines to `sh`, which runs `hello` and exits; the kernel shell reaps it, and never reports an unknown command.
- `tools/test-serial.sh userland` — pass (0; interactive). The M12 acceptance transcript through the real user shell, started by `usermode sh`:
  - `mkdir /notes`, `write /notes/hello.txt hello`, `cat /notes/hello.txt` → `hello`, `ls /notes` → `hello.txt`, `stat` → `file, 6 bytes`, `ls` → `bin/`, `notes/`;
  - `hello` (`sh: hello exited with 42`), `crash` (`sh: crash terminated by page fault (vector 14)`), `frobnicate` (`unknown command`), `cat /notes/missing.txt` (`NotFound`, exit 1), `mkdir /notes` again (`AlreadyExists`, exit 1);
  - `exit` → `usermode: exited with 0`, then `objects` and `mem` in the kernel shell match their pre-`sh` output (4 handles, 4 objects; the same frames in use; 0 user pages);
  - a second `usermode sh` still reads `hello` from `/notes/hello.txt`, then `exit` and `reboot`.
- `tools/test-serial.sh elf-malformed` — now also: archives with bad magic, truncation, and trailing bytes are rejected by the boot installer with file-system usage unchanged; a valid archive with one malformed program installs the good one and reports `initramfs: bad rejected: BadMagic`; installing over an existing directory is refused.
- **Existing cases:** all still pass. `elf`, `elf-malformed`, `process`, and `sched` take `hello` from the boot archive. `fs` measures data usage relative to boot and lists `bin` in `/`. `shell` runs `usermode` (usage), `usermode nosuch`, and `usermode hello`.
- **Mutation checks** (each reverted; the tests pass again):
  - grants resolved in the kernel's table instead of the caller's → `spawn` fails at `mkdir with arguments creates a directory`;
  - the returned process handle given `DUPLICATE` → `spawn` fails at `the process handle cannot be duplicated`;
  - arguments not copied to the child's stack → `spawn` fails at `mkdir with arguments creates a directory`;
  - `wait` reporting a still-running child as exited → the proxy dies (`the syscall proxy stopped: Exited(0)`);
  - the boot installer skipping `elf-check` → `elf-malformed` fails;
  - the kernel shell's foreground-child claim removed → `spawn` fails at `sh ran them and exited; the kernel shell reaped it` (the kernel shell ate `hello` and `exit`);
  - archive trailing-bytes check removed → `padding_truncation_and_trailing_bytes_are_rejected` fails;
  - canonical-offset check weakened → `offsets_and_lengths_must_be_canonical_and_in_bounds` and the single-byte-corruption test fail;
  - duplicate names allowed → `entry_corruption_is_rejected` fails;
  - a shell poll not stopping after a line → `a_poll_stops_after_each_line` fails;
  - grant rights truncated to 16 bits → `grant_records_round_trip` fails.
- `cargo clean`, then `tools/ci.sh all` — exit 0: fmt, metadata, 22 clippy runs with `-D warnings` (the workspace plus all 21 kernel test features), 135 host tests, the release image, and 21/21 QEMU cases. `tools/test-serial.sh --release` — 21/21.
- **Reproducible archive:** `target/initramfs.img` is 131,680 bytes, SHA-256 `f320db2b…c9cf`, both on macOS and in the Ubuntu 24.04 container.
  - The first container run produced a different archive. Only the programs' symbol tables differed: symbol names hash the package ID, which includes the checkout path.
  - Programs now link with `--strip-all`, and the two builds are byte-identical. The full checks below were rerun after that change.
- **Interactive smoke test:** `tools/run-qemu.sh` on the normal image, driven through stdin:
  - `mem`, then `usermode` (prints the usage), then `usermode sh`;
  - in `sh`: `help`, `ls /bin` (all 8 programs), `mkdir /a`, `write /a/b.txt one two`, `cat` (`one two`), `stat /a` (`directory, 1 entries`), `echo hi`, `hello`, `crash` (contained), `exit`;
  - back in the kernel shell: `objects` (4 handles), `mem` (still 549 frames in use, 0 user pages), `usermode ls /a` (`b.txt`), `uptime`, `reboot`.

  No panic.
- **Ubuntu 24.04 container matching the CI runner** (`ubuntu:24.04`, QEMU 8.2.2, source copied without `target/`), final tree: `tools/ci.sh all` exit 0 — 22 clippy runs, 135 host tests, 21/21 QEMU cases, including `spawn` and `userland`, and the same archive hash as macOS. An earlier container run, before `--strip-all`, also passed 21/21.
- **Reviewed against `docs/ARCHITECTURE.md`:**
  - §4: a child receives only handles its parent explicitly delegates, with equal or fewer rights, and the process handle cannot be passed on;
  - §14: programs are opened like files, beneath a directory handle, and spawned from the resulting `File` handle; no ambient program namespace.

  Path resolution and the file system remain in the kernel (ADR 0013), unchanged.

## Changed
- `system/process/initramfs/` — new: canonical archive format, parser, builder, and 8 host tests
- `tools/mkinitramfs/` — new host tool: `elf-check`-validated packing, with 3 host tests
- `runtime/native/` — new: `_start`, `Start` (grants and arguments), `main!`, typed wrappers for every syscall, `Out`, and the panic handler
- `system/shell/sh/`, `user-ls/`, `user-cat/`, `user-write/`, `user-mkdir/`, `user-stat/`, `user-crash/` — new user programs, each with its own `build.rs` and `link.ld`
- `system/utilities/hello/` — ported to the runtime; the same M8 behavior (prints, exits 42)
- `system/shell/sh/, system/utilities/*/build.rs`, `link.ld` — `-z norelro`, and `.data.rel.ro` in `.rodata` (lld's RELRO segment shared a page with `.bss`); `--strip-all` for a host-independent archive
- `protocols/kernel-abi/src/lib.rs` — `SPAWN` (17), `WAIT` (18), `InvalidImage` (15), and the `process` module (stack layout, program limits, `Grant`, `ExitStatus`, entry convention, `vector_name`); 3 new tests
- `system/shell/core/` — `Invocation::quit`, `Dispatch::Quit`, `Fallback`/`dispatch_or`, `Shell::with_fallback`/`has_quit`; a poll handles at most one line; 5 new tests
- `Cargo.toml`, `Cargo.lock`, `kernel/Cargo.toml` — 11 new workspace crates; the kernel depends on `initramfs`; `test-spawn` and `test-userland` features
- `kernel/src/process/mod.rs`, `process/syscalls.rs` — `create` with a grant source (kernel or caller) and argument bytes; `spawn_with_args`; `poll`; the `spawn` and `wait` syscalls; the test-only `child_grants`
- `kernel/src/process/loader.rs` — the ramdisk is the archive; `install`/`install_boot_programs` (to `/bin`); `read_program`; `start_program` (spawn by name); test helpers `boot_program`, `run_boot_hello`
- `kernel/src/scheduler/mod.rs` — `Block::Child`, woken when the child's slot has finished (or is free)
- `kernel/src/arch/x86_64/ring3.rs` — six entry registers (`r8`, `r9` for arguments); `FaultKind::vector`; `UserReturn::status`
- `kernel/src/process/usermode.rs` — stack layout from `abi::process`; `map_stack` copies arguments; dispatch for `spawn` and `wait`; `UserContext::handle`
- `kernel/src/objects/mod.rs` — `Thread.args` has six registers; `delegate` works from any table
- `kernel/src/syscall/fs.rs` — an empty path reads no memory (its pointer is not checked)
- `kernel/src/console/shell.rs` — `usermode <program> [arguments]`; the foreground child owns console input until reaped
- `kernel/src/main.rs` — `loader::install_boot_programs` at boot
- `kernel/src/console/mod.rs` — `inject_input` also for `test-spawn`
- `kernel/src/tests/mod.rs`, `kernel/src/tests/spawn.rs`, `kernel/src/tests/proxy.rs` — the `spawn` case; proxy `spawn`/`wait`/`child_grants`; `Counts` is `Clone`; `userland` runs the shell
- `kernel/src/tests/{elf,elf_malformed,process,sched,fs}.rs` — `hello` from the archive; archive install checks; relative data usage and `bin` in `/`
- `tools/build-image.sh` — builds the 8 programs (release), packs `target/initramfs.img`, and ships it as the ramdisk
- `tools/test-serial.sh` — `spawn` and `userland` cases (`wait_for_count`, `expect_next`); `shell` steps for `usermode` usage and names; `elf-malformed` expectations
- `docs/adr/0014-initramfs-archive.md`, `docs/adr/0015-user-spawn-and-process-abi.md` — new
- `docs/adr/0012-preemptive-scheduling-and-blocking.md` — pointer to the M12 input rules
- `docs/invariants.md` — R1–R5 new; U4, U10, U11, O4, O5, S6, and C1 updated
- `README.md` — the user shell, programs, `usermode` syntax, new cases, and crates
- `docs/status.md` — this ledger

## Decisions
- **Archive:** a flat, canonical format with one valid encoding, strictly parsed; built by a host tool that runs `elf-check` under the kernel's policy — [ADR 0014](adr/0014-initramfs-archive.md), R1, R2, R5.
- **Programs live in `/bin`:** they are copied into the RAM file system at boot, and spawned from a `File` handle holding `READ`, so running a program needs a capability (preferred option in the spec). The rejected alternative, a separate archive namespace, is recorded in ADR 0014.
- **User `spawn`/`wait`:** grants pass through a bounded array in user memory and are delegated from the caller's own table. The returned handle holds `READ` only. `wait` blocks on `Block::Child` and returns a 16-byte status record — [ADR 0015](adr/0015-user-spawn-and-process-abi.md), R3.
- **Child lifetime:** a child is killed when its last handle closes, or when its parent is destroyed; there are no orphans or re-parenting — R4.
- **Entry convention:** granted handles in `rdi`..`rcx`, argument bytes' address and length in `r8`/`r9`, copied to the top of the stack.
- **Console hand-off:** the kernel shell's `usermode` child is its foreground job and owns input until reaped. `sh` exiting or crashing returns control. A shell handles one line per poll — C1.
- **Programs are release builds** in every image, to fit the RAM file-system budget (ADR 0014).
- **Dependencies:** no external dependencies added (11 in-workspace crates).

## Known limitations
- A hung `sh` cannot be interrupted; only a reboot escapes it (no key sequence reaches the kernel shell).
- No pipelines, redirection, environment variables, current directory (beyond the passed base directory handle), or job control. `sh` runs one program at a time, in the foreground.
- **Fixed limits:** 8 user threads (`sh` plus at most 7 programs at once), 64 objects, 16 handles per process, 4 grants, 256 bytes of arguments, and programs of at most 48 pages. User programs have no heap.
- `/bin` is writable through any root handle with `WRITE`; spawn re-validates every image, but nothing protects the files.
- The eight installed programs use about 156 KiB of the RAM file system's 1 MiB budget.
- Files live in memory only and are lost at reboot.
- **GitHub CI:** hasn't run M10, M11, or M12 yet (not pushed).

## Next milestone
M13 — PCI, DMA, and VirtIO block device, as specified in `docs/BUILD_SPEC.md`; not started.

## Since M12: source layout (not a milestone)
- **What changed:** the repository now follows the source layout in `docs/ARCHITECTURE.md` §13, and CI enforces it. No behavior changed.
  - **Crates moved out of `crates/`** with `git mv`; package names unchanged:
    - into `kernel/`: the kernel crate, plus `kernel/handle-table` and `kernel/object-arena`;
    - `protocols/kernel-abi` (`abi`);
    - into `system/`: `filesystem/vfs`, `process/elf-check`, `process/initramfs`, `shell/core` (`shell-core`), `shell/sh` (`user-sh`), and `utilities/<name>` (`user-<name>`);
    - `runtime/native` (`user-runtime`);
    - into `tools/`: `boot-image` and `mkinitramfs`.
  - **Kernel modules are subsystem directories** under `kernel/src/`:
    - `boot/` (the bootloader configuration and `kernel_main`, out of `main.rs`);
    - `memory/`;
    - `scheduler/` (with `clock` and `task`);
    - `objects/`;
    - `syscall/`: dispatch and validation helpers, split out of `usermode.rs`, plus `console`, `handles`, `fs`, and `process` syscalls;
    - `process/` (with `loader` and `usermode`);
    - `console/` (with the recovery `shell`);
    - `filesystem/`;
    - `tests/` (the QEMU cases, formerly `qemu_tests`).
  - **Enforcement:** `tools/check-layout.sh` is the first step of `tools/ci.sh`. It checks:
    - the documented top-level and second-level directories;
    - subsystem-only `kernel/src`, and the known architectures;
    - that workspace members and packages agree;
    - BUILD_SPEC rule 8 (no assembly or `x86_64` crate outside `kernel/src/arch/`).
  - **Documentation:**
    - `AGENTS.md` gains a "Source layout" section;
    - `ARCHITECTURE.md` §13 lists every area and the rules;
    - the README, `BUILD_SPEC.md`, invariants, ADRs, and this ledger use the new paths. `docs/archive/` is left as a historical record.
- **Verified:**
  - **Layout check:** passes, and fails as intended on an undocumented kernel subsystem, a stray `kernel/src/*.rs`, an undocumented `system/` area, and assembly outside `arch/` (each tried and reverted, also under `/bin/bash` 3.2).
  - **Clean build:** `tools/ci.sh all` exits 0 (layout ok, 22 clippy runs, 135 host tests, 21/21 QEMU cases), and `tools/test-serial.sh --release` passes 21/21.
  - **Boot archive:** the hash changed to `71911203…61dc`, because panic locations embed the new relative source paths (for example `system/shell/core/src/editor.rs`).
  - **Ubuntu 24.04 container:** `tools/ci.sh all` exit 0 (layout ok, 22 clippy runs, 135 host tests, 21/21 QEMU cases), with the same archive hash as macOS.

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
- M9 — process and address-space objects: complete (commit `fce992f`); `BUILD_SPEC.md` then revised (M10 rewritten around M9's single-running-thread model; M12 adds user `spawn`/`wait` syscalls)
- M10 — preemptive user scheduling and blocking waits: complete (commit `c8c4b76`); no post-M10 plan revision; its console-input ownership defect fixed during M11
- M11 — VFS and writable RAM filesystem: complete (commit `0527fad`); `BUILD_SPEC.md` then revised for M10–M11 lessons (M12 gains user `spawn`/`wait` details, program location choice, recovery-console handoff, and resource limits; M14 gains file-system identity, an I/O error code, and name limits; M13, M16, and M22 account for non-preemptible syscalls, console ownership, and the missing user heap)
- M12 — initramfs userland and user-space shell: complete (commit `65df41a`); `BUILD_SPEC.md` then revised for M12 lessons (M13 inherits the single-frame allocator, the frozen kernel half, and the one-disk runners; M14 weighs a mount point against a separate root handle for M12's tools; M15 decides flushing and builds on the `userland` harness; M16, M18, and M22 account for the program-size limit, raw console input, and handle passing)
