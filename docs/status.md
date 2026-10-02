# Axiom status

## Current milestone
M16 — user-space text editor: complete

## Verified
- **Prerequisites** (on `b060cc3`): `docs/status.md` recorded M15 complete (commit `3e09cae`), with `persist`, `fat-write`, and the `fat32` write tests passing on macOS and in the Ubuntu 24.04 container.
- **Acceptance — scripted editing, `tools/test-serial.sh edit`:** pass (33), 29 checks.
  - **How it runs:** the kernel starts `/bin/edit` exactly as `sh` would (console and root directory). It injects each session's keystrokes into the console ring, 128 bytes at a time and only while the ring is empty, so none are dropped. Every session must consume exactly its keys. Results are read back through file syscalls (the syscall proxy). The disk is the nearly-full writable volume.
  - **Editing:**
    - `hello\rworld`, Ctrl-S, Ctrl-Q creates `disk/notes/new.txt` holding `hello\nworld` (exit 0);
    - End, ` twice`, Down, `done` edits `todo.txt` to `read the FAT twice\ndone`;
    - reopening `new.txt` and using Down, Home, Delete, `W`, Up (to the goal column), End, and `!` gives `hello!\nWorld`;
    - save as (Ctrl-W, seven Backspaces, `copy.md`, Enter), then `C` and Ctrl-S, writes `copy.md` (`Chello!\nWorld`) and leaves `new.txt` unchanged;
    - a file on the RAM file system is created and saved too;
    - no temporary file is left.
  - **Quitting:**
    - `X`, Ctrl-Q, Ctrl-Q quits and discards the change;
    - `X`, Ctrl-Q, `Y`, Ctrl-S, Ctrl-Q keeps both keys (`XYhello!\nWorld`): the key after the warning keeps editing.
  - **Temporary names:** with `.EDIT-0.TMP` already present, a save succeeds without touching it (it reads back as `.edit-0.tmp`, since the disk ignores case), and leaves no other temporary file.
  - **Limits:**
    - `big.bin` (100,000 bytes) and a directory are not opened (exit 1);
    - in a 65,533-byte file, typing `0123456789` inserts only `012`, and the save gives exactly 65,536 bytes;
    - that file opens; one byte more and it does not.
  - **Storage failures** (each save fails, the file is unchanged, and no temporary file is left):
    - **a full disk:** the disk is left with exactly one free cluster, and a 624-byte save fails (`NoSpace`);
    - **a failing device:** with device writes failing (`block::fail_writes`) while the volume was unclean, the save fails (`Io`), and the disk is then degraded;
    - **a read-only disk:** after a remount (read-only, not cleanly unmounted), the save fails (`Unsupported`).
  - **Afterwards:** every count is back at baseline, the RAM tree is consistent, and the disk has 0 lost clusters.
  - **What the user saw:** the serial log shows each message: `saved 11 bytes to …`, `unsaved changes: Ctrl-Q again discards them`, `too large (100000 bytes; the limit is 65536)`, `is a directory`, `buffer full (65536 bytes): nothing inserted`, and the three distinct failures (`no space left on the disk`, `I/O error, disk now read-only`, `the disk is read-only`, each `… is unchanged`).
  - **The host** (`mkfatdisk --list`) reads `/notes/todo.txt 24`, `/notes/new.txt 14`, `/notes/copy.md 13`, `/hello.txt 25`, and `/big.bin 100000`. `mkfatdisk --check` passes (`0 lost, unclean`, as the injected failure leaves it).
- **Acceptance — reboot preserves the edit, `tools/test-serial.sh editor`:** pass (two interactive boots on one image, each status 0).
  - **Boot 1, through `sh`, with raw keystrokes** (the harness's new `r:` and `q:` steps):
    - `edit /disk/notes/todo.txt` (the status line says `13 bytes; Ctrl-S save, …`);
    - End and ` persisted` (`line 1, column 23`), then Ctrl-S (`saved 23 bytes to /disk/notes/todo.txt`);
    - `!`, then Ctrl-Q (`unsaved changes: …`), then Ctrl-Q again: back at the `sh` prompt;
    - `cat` gives `read the FAT persisted`, without the discarded `!`, and `ls /disk/notes` gives only `todo.txt`.
  - **The host:** `/notes/todo.txt 23`, and the check passes, clean.
  - **Boot 2:** `cat /disk/notes/todo.txt` gives `read the FAT persisted`, and the host check is still clean.
- `cargo test --workspace --exclude kernel` — pass, 224 host tests: the previous 195, plus `edit-core` 29 (new).
  - **`text`:** in-place inserts and removals within the capacity, a refused insert changing nothing, and line arithmetic.
  - **`keys`:**
    - plain bytes, control keys, and ignored bytes;
    - both escape-sequence forms;
    - every split of a sequence across reads;
    - unknown, malformed, abandoned, and over-long sequences;
    - a lone Escape;
    - 200,000 biased random bytes, never panicking, with the parameter buffer bounded.
  - **`screen`:** rows, tildes, the status line, and the cursor on a VT100 model; horizontal scrolling and clipping; the alternate screen.
  - **`editor`:**
    - typing, moving, and deleting;
    - the goal column;
    - a full buffer (Enter included);
    - the two-step quit;
    - save and save as with success, failure, and sync failure;
    - an unnamed buffer;
    - a left-behind temporary file named;
    - the view following the cursor;
    - the status line.
  - **`file`** (a fake storage with failure injection, case-insensitive like `/disk`):
    - loading existing, new, oversized, and directory paths, a file exactly the buffer's size, short reads, and a file that grows while it is read;
    - saving through a temporary file and a rename;
    - temporary names never reusing an existing name in any case;
    - every failing step (create, write `NoSpace`/`Io`, rename) leaving the file as it was and removing the temporary file;
    - a temporary file that cannot be removed being reported;
    - a failed sync reported after the contents are in place;
    - bad targets refused before anything is created;
    - distinct messages for `NoSpace`, `Io`, and `Unsupported`.
  - **`Line`:** truncation on character boundaries.
- **Mutation checks** (each applied by script, which asserts that its replacement matched, then reverted; the tests pass again):
  - **`edit-core`** (host):
    - the temporary name fixed at attempt 0 → `temporary_names_never_reuse…`;
    - the temporary file not removed after a failure → three tests;
    - renaming before writing → three tests;
    - a dirty quit quitting at once, or the key after the warning dropped → `quitting_with_unsaved_changes…`;
    - a failed save clearing the dirty flag → `save_and_save_as_report_back`;
    - no capacity check on insert → two tests;
    - over-long sequences still decoded → `unknown_malformed_and_overlong…`;
    - CR LF as two Enters → `plain_bytes_and_control_keys`;
    - a file that grows while it is read, loaded short → `a_file_that_grows…`.
  - **The program** (QEMU):
    - messages drawn only at the end of a read → `edit` fails (no status messages in the log);
    - the original file left open after loading → `edit` fails at its first save.
  - **Not caught:**
    - Removing the editor's own `sync`. The rename is a namespace change on `/disk`, which the kernel already syncs before returning (ADR 0018), so the editor's sync only adds the error report.
    - Removing the size check before reading. Reading stops at the buffer's end and reports `TooLarge` anyway, so the check is defense in depth.
- **Found during development:**
  - **Messages could be skipped.** The editor drew once per console read. Keys arriving in one read (typed ahead, or injected) could overwrite a save's result, or the quit warning, before it was ever drawn. It now draws right after any key that leaves a message.
  - **The nearly-full image already has a `filler.bin`.** The test's own filler first truncated it and freed the volume. The test now checks that exactly one cluster is free before the full-disk save.
  - **The harness:** a raw step's match count from `grep` failed under `pipefail` when there was no match yet, and `set -e` silently ended the run. It needs `|| true`, like the other counts.
  - **ADR 0018 gave `NoSpace` as 11;** it is 12. Corrected.
- **The program:** `user-edit` is 37 KB on disk and 25 pages in memory (two load segments: 7 pages of code and read-only data, and 18 of data with the 64 KiB buffer), within the 48-page limit. The boot archive has 12 programs (216 KiB).
- **Final runs:**
  - `cargo clean`, then `tools/ci.sh all` — exit 0: layout ok, fmt, metadata, 27 clippy runs (the workspace plus all 26 kernel test features), 224 host tests, the release image, and 28/28 QEMU cases (`edit` new, and `editor` counted once for its two boots).
  - `tools/test-serial.sh --release` — 28/28.
  - **Ubuntu 24.04 container matching the CI runner** (QEMU 8.2.2, Ubuntu OVMF; source copied without `target/`): `tools/ci.sh all` exit 0 — layout ok, 27 clippy runs, 224 host tests, 28/28 QEMU cases. The boot archive (12 programs) is byte-identical on both hosts: SHA-256 `5aa594a6…638c0d`.
- **Interactive smoke test:** four boots of `tools/run-qemu.sh` (normal image) on one data volume (`--keep-disk` after the first), driven through stdin:
  - **boot 1:**
    - `edit /disk/notes/smoke.md` starts a new file;
    - `# Smoke`, two Enters, and `typed in QEMU`, then Up, Up, End, and `!`; Ctrl-S gives `saved 23 bytes`;
    - a mistyped save as (`/disk/notes//disk/smoke-copy.md`) is refused with `save failed: no such directory; … is unchanged`;
    - one Ctrl-Q quits, since the buffer was saved;
    - `cat` shows the file, `mem` shows 563 frames in use (as in M15), and `reboot`.
  - **boot 2:** `cat /disk/smoke-copy.md` is `NotFound` (the failed save created nothing).
  - **boot 3:** a correct save as writes `/disk/smoke-copy.md`.
  - **boot 4:** both files read back.
  - **the host:** the check gives `ok: 12 files, 4 directories, 250 clusters used, 68302 free, 0 lost, clean`, and both files list with the same size and hash.

  No panic.
- **Reviewed against `docs/ARCHITECTURE.md`:** the editor is a user program reached only through its granted console and directory handles. Its logic is a host-tested library inside the program's directory (§13, noted there), and it uses no kernel internals.

## Changed
- `system/utilities/edit/` — new program `user-edit`: the console, the `Storage` over file syscalls, a buffered screen writer, and the main loop.
- `system/utilities/edit/core/` — new `no_std` library `edit-core`:
  - `text` (the bounded buffer), `keys` (the decoder), `screen` (ANSI frames), `editor` (the state machine), and `file` (load, save, messages);
  - `Line`, a fixed-capacity string;
  - 29 host tests.
- `runtime/native/src/lib.rs` — `Region`, a static byte region claimed once.
- `kernel/src/tests/edit.rs`, `tests/mod.rs` — the `edit` case.
- `kernel/Cargo.toml` — the `test-edit` feature.
- `kernel/src/console/mod.rs` — `inject_input` also for `test-edit`.
- `kernel/src/devices/block.rs` — `fail_writes` also for `test-edit`.
- `tools/test-serial.sh`:
  - raw-key steps `r:TEXT>>KEYS` and `q:KEYS`, and `expect_seen`;
  - the `edit` case, and the two-boot `editor` case.
- `tools/build-image.sh` — ships `edit`.
- `Cargo.toml`, `Cargo.lock` — the two new packages.
- `docs/adr/0019-user-space-text-editor.md` — new.
- `docs/adr/0018-fat32-writes-and-durability.md` — `NoSpace` is 12.
- `docs/invariants.md` — R6.
- `docs/ARCHITECTURE.md` §13 — a program's own library may sit in its directory.
- `README.md` — the editor, the program table, the cases, and the layout.
- `docs/status.md` — this ledger.

## Decisions
All recorded in [ADR 0019](adr/0019-user-space-text-editor.md):
- **Placement:** a user program (`edit`) and a host-tested library (`edit-core`) inside its directory.
- **The buffer:** a static 64 KiB buffer through `user_runtime::Region`, instead of a user memory syscall.
- **The terminal:**
  - ASCII editing on a fixed 80x24 VT100 terminal, on the alternate screen;
  - one byte per cell, with bytes preserved;
  - full redraws, plus an immediate redraw for messages.
- **Keys:**
  - Ctrl-S save, Ctrl-W save as, Ctrl-Q quit (twice with unsaved changes; any other key keeps editing), Ctrl-C/Escape cancel;
  - escape sequences decoded across reads, unknown ones dropped.
- **Saving:**
  - the original is closed after loading;
  - each save writes a temporary file (exclusive create beside the target), renames it over the target, and syncs;
  - the crash window between the rename's two steps is documented;
  - a failure leaves the file as it was and keeps the buffer.
- **Distinct messages** for `NoSpace`, `Io`, and `Unsupported`.
- **Dependencies:** none new (`edit-core` depends only on the workspace's `abi`).

## Known limitations
- **ASCII only:** UTF-8 bytes are ignored as input, and shown as `?` (one per byte) when present in a file.
- **A fixed terminal size:** 80x24 is assumed, with no resize handling.
- **64 KiB per file, one buffer;** no undo, search, or clipboard. The terminal limit applies: pastes larger than the 255-byte console ring lose bytes in the kernel, before the editor sees them.
- **Saving needs room for two copies** while the old one exists. A crash during the rename leaves the disk read-only until repaired (ADR 0018).
- **Lost keys:** keys typed ahead on the `sh` command line stay with `sh`, and keys still unread at quit are dropped.
- **Every frame is a full redraw** (about 2 KB over serial).
- **GitHub CI:** hasn't run M16 yet (not pushed).

## Next milestone
M17 — channel IPC and a first user-space service, as specified in `docs/BUILD_SPEC.md` (the post-M16 revision put IPC ahead of networking, which moved to M18–M24); not started.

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
- M13 — PCI, DMA, and VirtIO block device: complete (commit `42d3b24`); `BUILD_SPEC.md` then revised for M13 lessons (M14 inherits the polled block API, the `FS`/`BLOCK` lock order and latency, a per-run shared FAT image, and fixed-time image building; M15's multi-boot cases reuse one disk; M17 shares the VirtIO transport and needs multiple in-flight chains and a receive poller)
- M14 — read-only FAT32 data filesystem: complete (commit `9102f07`); `BUILD_SPEC.md` then revised for M14 lessons (M15 inherits a read-only-minded backend: caches, cursor, chain memo, and location ids to keep exact; open-file unlink semantics; writable per-case disks; two write gates; long names for new files; FAT copies and FSInfo; a nearly-full fixture for disk-full tests)
- M15 — writable FAT32 and persistence: complete (commit `3e09cae`); `BUILD_SPEC.md` then revised for M15 lessons (M16 inherits a rename-based save that is `Busy` over an open file and has a crash window between its two steps, explicit `sync` for durability, distinct `NoSpace`/`Io`/`Unsupported` failures with deterministic triggers, and a multi-boot harness that needs a raw-keystroke step kind; M23 must reject trees FAT cannot represent; new notes on OVMF's `NvVars`, `fatfs` quirks, and stale copied build artifacts)
- M16 — user-space text editor: complete (commit `875ac3a`); `BUILD_SPEC.md` then revised for M16 lessons and the IPC decision: a new M17 (channel IPC with handle transfer, proven by a user-space service) precedes networking, which becomes M18–M23 with Git at M24; 0.3 is reached and 0.4 now includes IPC; M17 inherits the reserved `Channel` kind, spawn-time delegation, the release-batch bound, fixed arena and handle-table sizes, the no-lost-wakeup rule, and the next ABI numbers (syscall 20, error 18); new notes on testing user programs from kernel code, `Region`, typed-ahead keys, raw-key harness steps, and `grep` under `pipefail`
