# Axiom status

## Current milestone
M15 — writable FAT32 and persistence: complete

## Verified
- **Prerequisites** (on `8902fbc`): `docs/status.md` recorded M14 complete (commit `9102f07`), with the `fat` and `disk` cases and the `fat32` corruption tests passing on macOS and in the Ubuntu 24.04 container.
- **Acceptance — `tools/test-serial.sh persist`:** pass (two interactive boots on one image, each status 0).
  - **Boot 1** (`/disk` mounted `read-write`), through `sh`:
    - `write /disk/notes/hello.txt hello` and `write /disk/notes/MixedCase.md mixed case`;
    - `cat` gives `hello`, and `ls /disk/notes` gives `todo.txt hello.txt MixedCase.md`;
    - `rm /disk/README.TXT`, `mkdir /disk/made`, and `rmdir /disk/made` succeed silently;
    - `rmdir /disk/notes` is `NotEmpty`, and `rm` of a missing file is `NotFound` (both exit 1);
    - `sync`, `exit`, and the kernel shell's `reboot`.
  - **The host, between boots** (`mkfatdisk --list` through `fatfs`, an independent reader):
    - `/notes/hello.txt 6` and `/notes/MixedCase.md 11`, with the exact name and case;
    - no `README.TXT`;
    - the fixture's other files are unchanged.

    `mkfatdisk --check` (the kernel's structural check on the host) prints `ok: … 0 lost, clean`.
  - **Boot 2** (the same image, remounted `read-write`):
    - `cat /disk/notes/hello.txt` gives `hello`, and `ls /disk/notes` gives the same three names;
    - `stat` gives `MixedCase.md` 11 bytes;
    - `ls /disk` lacks `README.TXT`.

    The host check is still clean afterwards.
- **Acceptance — `tools/test-serial.sh fat-write`:** pass (two boots of one nearly-full writable volume).
  - **Boot 1** (status 33): 63 checks from ring 3, through the syscall proxy holding the root handle.
    - **Mount:** read-write, with exactly 64 free clusters, consistent and clean.
    - **Writes:**
      - an overwrite in place marks the volume unclean, and its last close makes it clean again;
      - an append across 5 new clusters takes exactly 5;
      - created names keep their case (`hello.txt`, `MixedCase.md`, `UPPER.TXT`);
      - `HELLO.TXT` beside `hello.txt` is `AlreadyExists`, and `a:b` is `InvalidPath`.
    - **Namespace:**
      - `mkdir` is synced at once;
      - `rmdir` of a non-empty directory is `NotEmpty`;
      - renames work across directories and onto a file (which replaces it);
      - a directory moves, but never beneath itself (`InvalidArgument`);
      - every cluster comes back.
    - **Open files:** an open file cannot be unlinked, renamed, or replaced (`Busy`), and the refusals changed nothing.
    - **Disk full:**
      - 1,000-byte writes stop with `NoSpace`, leaving the size unchanged;
      - 512-byte writes then fill the volume to exactly 0 free clusters;
      - `mkdir` is `NoSpace`;
      - the full volume is consistent, every byte before the refusal reads back, and unlinking returns every cluster.
    - **Truncation:** `big.bin` truncated to 1,000 bytes frees exactly 194 of its 196 clusters. Growing it to 3,000 bytes zero-fills.
    - **Durability:** `sync` succeeds and leaves the volume clean with no pins. A remount (unmount and mount from the device) is read-write and reads every change back.
    - **Injected write failure** (the block layer fails every write as `S_IOERR`):
      - a write is `Io`, and the volume is degraded;
      - `mkdir` and `sync` are then `Io`, even with the device working;
      - the last close reports `objects: sync on close failed: Io`;
      - a remount is read-only (not cleanly unmounted), reads `Jello` without the failed write, refuses writes (`Unsupported`), and is structurally sound.
    - **Leaks:** every count is back at baseline.
  - **The host check, between boots:** the volume is consistent and unclean (`0 lost, unclean`). The listing has every expected size: `/hello.txt 25`, `/notes/todo.txt 3013`, `/notes/hello.txt 6`, `/notes/MixedCase.md 8`, `/notes/UPPER.TXT 5`, `/big.bin 3000`.
  - **Boot 2** (interactive, status 0): `Axiom: /disk: … read-only (not cleanly unmounted)`.
    - `cat` gives `Jello`, and `ls` gives the four names;
    - `write` is `Unsupported` (exit 1), and `sync` succeeds (nothing to sync on a read-only volume);
    - the host check is still `unclean`.
- `cargo test --workspace --exclude kernel` — pass, 195 host tests: the previous 177, plus `fat32` 15, `vfs` 1, and `mkfatdisk` 2 (`abi`'s frozen-number test now covers `SYNC` = 19).
  - **`fat32` writes**, on `fatfs`-built images. Every test reads results back with `fat32`, cross-checks with `fatfs`, and runs the structural check, which must find 0 lost clusters and an exact kept free count:
    - **mount modes:** a read-only device; clean; unclean (read-only, refusing before any lookup);
    - **writes:** overwrite and multi-cluster extend, then sync, with the clean-flag protocol and a second sync that writes nothing;
    - **gaps:** gaps read as zero even over stale bytes; truncation to zero and growth;
    - **names:** created names keep their case, upper-case 8.3 stays short, aliases are unique, and invalid names are refused;
    - **directories:** growth past one cluster, then unlink and `rmdir` returning every cluster, with every long-name slot deleted;
    - **removal rules:** `NotEmpty`, `IsDirectory`, `NotDirectory`, and `Busy` for open nodes;
    - **renames:** replace, move, case change, and directory moves updating `..`, including `fatfs` directories whose `.`/`..` carry long-name entries; cycles refused;
    - **disk full:** refused with nothing changed;
    - **failures:** a failed write degrades the volume; a failed flush degrades it; a read failure degrades it only after the operation changed something;
    - **corrupt chains:** refused, with nothing freed;
    - **a randomized model test:** 300 operations compared with an in-memory model, then read by `fatfs`;
    - **names:** short-name and alias generation, and long-name entry padding.
  - **`vfs`:** `unmount` refuses while pinned, and releases the mount point.
  - **`mkfatdisk`:**
    - `--nearly-full` leaves exactly the free clusters asked for;
    - `--check` passes on a fresh volume and reports a cross-link as `Corrupted`.
- **Mutation checks** (each applied by script, which asserts that its replacement matched, then reverted; the tests pass again):
  - **`fat32`** (host tests):
    - no degrade after a half-done operation → `a_read_failure_degrades_only_after_the_operation_changed_something`;
    - the clean flag never cleared → three tests;
    - the clean flag never set by `sync` → `overwrite_extend_and_sync…`;
    - only one FAT copy written → the structural check (`the FAT copies differ`);
    - no space check → `a_full_disk_refuses…`;
    - gaps not zeroed → `gaps_read_as_zero…` and the model test;
    - the free count not kept on free → three tests;
    - an unclean volume mounted read-write → `modes_follow…`;
    - pins ignored by remove, or by rename → `nested_directories_and_removal_rules`;
    - a directory moved beneath itself, or `..` not updated → `renames_move_replace_and_refuse_cycles`;
    - lowercase 8.3 names stored without a long name → `created_names_keep_their_case…`;
    - a shrink not freeing its tail → two tests;
    - the read-only refusal moved after the lookups → `modes_follow…`;
    - the cross-link check removed → `mkfatdisk`'s `the_check_passes…_fails_on_a_cross_link`.
  - **Gaps found and closed:**
    - long-name entries left behind on delete, and truncation to zero leaking its chain, were not caught at first;
    - the tests now check the deleted slots and truncate to zero, and both mutations fail them.
  - **Kernel and harness** (QEMU):
    - a written file's close not syncing → `fat-write` fails at `the last close syncs it`;
    - namespace changes not synced → `fat-write` fails at `a namespace change is synced at once`;
    - the `sync` syscall doing nothing → `fat-write` fails at `and refuses to be marked clean`;
    - the data disk never writable → `persist` fails (`read-only`, `Unsupported`);
    - no firmware variable store → `fat-write` fails with 60 free clusters instead of 64 (OVMF's `NvVars` file).
  - **Not caught:** removing the `reboot` sync. `sh`'s commands always leave the volume synced, so no scripted path reaches `reboot` with a dirty volume; the sync is defense in depth.
- **Found during development:**
  - **The firmware wrote the data disk.** With no UEFI variable store attached, OVMF saves its variables as an `NvVars` file on the first writable FAT volume it finds. That was the data disk once it became writable (1,539 bytes, 4 clusters), before the kernel booted. Every boot now gets a fresh copy of the variable-store template (D5, ADR 0018).
  - **`fatfs` reports free space from FSInfo**, which was 4 clusters off on the built image, so `--nearly-full` counts with `fat32`.
  - **`fatfs` puts long-name entries before `.` and `..`**, so `..` is found by name, not at slot 1. Its `..` for children of the root names the root cluster, not 0; the check accepts both.
  - **A short name with an embedded space** (`sp ace.txt`) was accepted as 8.3. It now gets a long name.
- **`tools/check-layout.sh`** passes. The new programs sit in the documented `system/utilities/`, and no new directory areas were needed.
- **Final runs** (on the final tree):
  - `cargo clean`, then `tools/ci.sh all` — exit 0: layout ok, fmt, metadata, 26 clippy runs (the workspace plus all 25 kernel test features), 195 host tests, the release image, and 26/26 QEMU cases (`fat-write` and `persist` counted once each, two boots apiece).
  - `tools/test-serial.sh --release` — 26/26.
  - **Ubuntu 24.04 container matching the CI runner** (QEMU 8.2.2, Ubuntu OVMF with `OVMF_VARS_4M.fd` found beside `OVMF_CODE_4M.fd`; source copied without `target/`): `tools/ci.sh all` exit 0 — layout ok, 26 clippy runs, 195 host tests, 26/26 QEMU cases. The boot lines match macOS: `read-only (device)` on the shared image, `read-write` on the `persist` and `fat-write` disks, and `read-only (not cleanly unmounted)` on `fat-write`'s second boot. The copy predates three wording-only edits (a doc comment in `fat32`, ARCHITECTURE §13, ADR 0017's status), which the macOS runs include.
- **Interactive smoke test** (`tools/run-qemu.sh`, normal image, driven through stdin):
  - **boot 1** (`read-write`): in `usermode sh`, `write /disk/notes/smoke.txt persisted across boots`, `mkdir /disk/smoke`, `ls /disk`, `rm /disk/hello.txt`, `sync`, and `exit`; then `mem` (563 frames in use, as in M14) and `reboot`;
  - **boot 2** (`tools/run-qemu.sh --keep-disk`, `read-write`): `cat /disk/notes/smoke.txt` gives `persisted across boots`, `ls /disk` lacks `hello.txt`, and `rmdir /disk/smoke`;
  - **the host:** `mkfatdisk --check target/fat-disk.img` gives `ok: 10 files, 4 directories, 248 clusters used, 68304 free, 0 lost, clean`, and there is no `NvVars`.

  No panic.
- **Reviewed against `docs/ARCHITECTURE.md`:** the backend still speaks the `vfs::FileSystem` node protocol, and sync points are orchestrated in `kernel/src/filesystem`. `fat32` stays kernel-resident scaffolding (§10, ADR 0013, ADR 0017). The block-layer test hook is gated on a test feature.

## Changed
- `system/filesystem/fat32/src/write.rs` — new: the write path in ADR 0018's order:
  - the clean flag, FSInfo, mirrored FAT copies, and an exact free count;
  - allocation, extend, truncate, create with long names and aliases, delete, `mkdir`/`rmdir`, and rename (including replace and directory moves);
  - `mutate` (degrade on a half-done operation) and `sync`;
  - the structural `check`.
- `system/filesystem/fat32/src/lib.rs`:
  - the `Disk` trait gains `write`, `flush`, and `writable`;
  - the geometry gains reserved sectors, FAT count, mirroring, and FSInfo;
  - entries record their long-name slots;
  - a pin table, mount modes (`Mode`), the degraded state, and the mutating `FileSystem` methods.
- `system/filesystem/fat32/src/tests/writes.rs`, `tests.rs` — the write tests (a writable test disk with write, flush, and read failure injection).
- `system/filesystem/vfs/src/lib.rs`, `mount.rs`:
  - `FileSystem::sync`;
  - `OpenFile` records whether it wrote;
  - `Mounted::unmount` and sync dispatch.
- `protocols/kernel-abi/src/lib.rs` — `SYNC` = 19; `UNLINK`'s note on `/disk`.
- `runtime/native/src/lib.rs` — `sync`.
- `system/utilities/rm`, `rmdir`, `sync` — new programs (`user-rm`, `user-rmdir`, `user-sync`).
- `kernel/src/filesystem/mod.rs`:
  - `BlockDisk` writes and flushes (writable only on the `axiom-data` device when it is not read-only);
  - mount modes and `mode_name`;
  - `sync`, `close_file`, `disk_mode`, and `disk_free`;
  - test hooks `remount_disk` and `disk_check`.
- `kernel/src/syscall/fs.rs`, `syscall/mod.rs`:
  - the `sync` syscall;
  - namespace changes synced;
  - descriptions marked written by create, truncate, and `truncate`.
- `kernel/src/objects/mod.rs` — the last close of a written description syncs, and reports failure on the console.
- `kernel/src/console/shell.rs` — `reboot` syncs first.
- `kernel/src/boot/mod.rs` — the boot line names the mount mode.
- `kernel/src/devices/block.rs` — `write` and `flush` used outside tests; `fail_writes` (test kernels).
- `kernel/src/tests/fat_write.rs`, `tests/mod.rs`, `tests/proxy.rs` — the `fat-write` case, and the proxy's `sync`.
- `kernel/Cargo.toml` — the `test-fat-write` feature.
- `tools/mkfatdisk/` — `--nearly-full`, `--check`, and 2 tests; `fat32` and `abi` become normal dependencies.
- `tools/mkdatadisk/src/lib.rs` — `NEARLY_FULL_FREE`.
- `tools/qemu-env.sh`:
  - the `fat-rw`, `fat-full`, and `keep` disk kinds;
  - the firmware variable store (`OVMF_VARS`, `prepare_firmware_vars`).
- `tools/test-serial.sh`:
  - multi-boot cases (`case_boots`, sessions `CASE-N`), `fat-write`, and `persist`;
  - host checks between boots;
  - mode-aware boot lines for `fat` and `disk`.
- `tools/run-qemu.sh` — a writable volume, `--keep-disk`, and the variable store.
- `tools/build-image.sh` — the three new programs.
- `Cargo.toml`, `Cargo.lock` — the new programs, and `mkfatdisk`'s dependencies.
- `docs/adr/0018-fat32-writes-and-durability.md` — new.
- `docs/invariants.md`:
  - V12–V15 new;
  - V9 rewritten;
  - V3, V5, A6, and D5 updated.
- `README.md` — persistence, the new programs and cases, the options, and the layout.
- `docs/status.md` — this ledger.

## Decisions
All recorded in [ADR 0018](adr/0018-fat32-writes-and-durability.md):
- **Writing:** write-through with a per-operation write order; no write-back cache.
- **Durability:**
  - the clean flag (FAT entry 1, bit 27), cleared before the first change and set by `sync`;
  - an unclean volume mounts read-only, and the kernel never repairs.
- **Sync points:** the `sync` syscall (19, any file or directory handle with `WRITE`), the last close of a written description, every namespace change on the disk, and the kernel shell's `reboot`. After `write` alone, data is on the device but not promised durable.
- **Failures:**
  - `NoSpace` changes nothing;
  - a failed device write or flush, or `Io`/`Corrupted` after an operation's first change, degrades the volume (changes and `sync` are `Io` until remount);
  - corrupt chains are refused.
- **Open files on `/disk` cannot be unlinked or renamed** (`Busy`). The RAM file system keeps unlink-while-open.
- **Names:** long names for anything but upper-case 8.3; `BASE~N` aliases; fixed 1980-01-01 dates (no clock).
- **FSInfo:** marked unknown, not maintained.
- **The harness:**
  - multi-boot cases on one image, with host checks between boots;
  - per-boot UEFI variable stores, so the firmware writes no disk.
- **Dependencies:** no new external crates. `mkfatdisk` now depends on the workspace's `fat32` and `abi` for `--check` (previously test-only).

## Known limitations
- **Not crash-atomic.** A crash mid-operation leaves a volume that is detected (unclean) and mounted read-only, never repaired. Repair needs a host `fsck.fat` or a rebuild.
- **The `reboot` sync is not exercised** by any test (see mutation checks).
- **The device's flush** cannot be observed in QEMU: durability is verified by remounting and by host reads, not by power loss.
- **No timestamps; FSInfo not maintained.** One writer at a time (`FS` lock). The kernel holds `FS` while waiting for the disk, up to 1 s per request on a failing device.
- **Cost:** the first change after a sync costs about 4 requests, and a sync about 4 more. Free space is counted once per mount (one FAT pass).
- **Handle close cannot report a sync failure**; it is printed on the console. Programs call `sync` to know.
- **GitHub CI:** hasn't run M15 yet (not pushed).

## Next milestone
M16 — user-space text editor, as specified in `docs/BUILD_SPEC.md`; not started.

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
