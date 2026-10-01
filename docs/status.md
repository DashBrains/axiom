# Axiom status

## Current milestone
M14 — read-only FAT32 data filesystem: complete

## Verified
- **Prerequisites** (on `61a2c7b`): `docs/status.md` recorded M13 complete (commit `42d3b24`). Its `block` case passed on macOS and in the Ubuntu 24.04 container, and the kernel read the separate data disk.
- `cargo test --workspace --exclude kernel` — pass, 177 host tests: the previous 156, plus `vfs` 5 (mount), `fat32` 13, and `mkfatdisk` 3 (all new); `abi` still 17, now covering error codes 1–17.
  - **`vfs` mount** (`Mounted<RamFs, RamFs>`):
    - paths cross into the mounted volume, including `..` inside it, and the mount point shows the mounted root;
    - ids differ across volumes, and unknown tags are `NotFound`;
    - the mount point cannot be removed (`Busy`), unlinked (`IsDirectory`), renamed, or renamed over (`Busy`), and cross-volume renames are `Unsupported`, while each volume works as usual;
    - mounting needs an existing, empty directory, only once, and pins it;
    - without a mount, nothing changes.
  - **`fat32`**, on images built by `fatfs`:
    - mount and geometry;
    - root listing in disk order, with long names, the 8.3 alias for a 70-byte name, and a 40-file directory spanning clusters;
    - case-insensitive lookup;
    - exact reads of a 196-cluster file, a fragmented file, an empty file, and windows across cluster boundaries (including backwards and at `u64::MAX`);
    - NT case flags (with the long-name entry removed);
    - `stat` and every mutation `Unsupported`, plus pin counting;
    - the sector cache serves repeat walks;
    - 14 boot-sector corruptions refused with specific errors (signature, jump, sector size, cluster size, layout, FAT16, too few clusters, FAT too small, root cluster, truncated disk, overflowing layout, not FAT, unreadable);
    - corrupt chains (a loop, a free, bad, or out-of-range entry mid-chain, a free/bad/reserved last entry, truncation, an over-long chain);
    - oversized and inconsistent metadata (a size beyond the volume, cluster 0 with data, a subdirectory outside the data area, a looping directory);
    - broken long names fall back to short names;
    - device errors are `Io`;
    - 600 rounds of random bit flips in the boot sector, FAT, and root directory never panic and never read outside the disk (the test disk panics on any such read).
  - **`mkfatdisk`:** two builds are byte-identical; the `fatfs` listing shows every fixture file; and the kernel's `fat32` parser reads exactly what `fatfs` wrote, including `fatfs`'s 8.3 alias for the over-long name.
- `tools/test-serial.sh fat` — pass (33), 44 checks from ring 3 (the syscall proxy holding the root handle):
  - **listing and stat:** `/disk` lists the fixture in disk order (3 directories), `stat /disk` gives 10 entries, `hello.txt` 25 bytes, and `/` lists `disk`.
  - **reads:** `hello.txt`, `big.bin` (100,000 bytes in 1,000-byte syscalls), `fragmented.bin`, and `empty.txt` read back exactly, with at most 3 block requests per sequential read syscall (checked ≤ 4). Windows at 510, 4095, 60,000, 512, and 99,997 are exact, and a read at the end returns nothing.
  - **names:**
    - `disk/HELLO.TXT` opens, but `DISK/hello.txt` does not, since the RAM mount point is case-sensitive;
    - `disk/notes/../hello.txt` resolves;
    - the 8.3 alias opens, while the 70-byte name is `InvalidPath`;
    - nested paths resolve;
    - a `/disk` handle is a base, and `../bin/sh` beneath it is `InvalidPath`;
    - a missing name is `NotFound`, and a file inside a path `NotDirectory`.
  - **read-only:** creating, writing, truncating, `mkdir`, `unlink`, `rmdir`, and both kinds of rename are `Unsupported`; the mount point cannot be removed or renamed (`Busy`) or recreated (`AlreadyExists`); the content is unchanged.
  - **programs:** `/disk/bin/hello` spawns and exits 42.
  - **device errors:** a lost request times out, a read of an uncached sector then fails with `Io`, and after `reinitialize` the same read is exact.
  - **leaks:** no disk node stays pinned, and every count (including RAM file-system usage and disk pins) is back at baseline.

  Boot reports `Axiom: /disk: FAT32, 68552 clusters of 512 bytes, read-only`.
- `tools/test-serial.sh disk` — pass (0; interactive). Through `sh`:
  - `ls /disk` gives the 10 entries in order;
  - `cat /disk/hello.txt` and `cat /disk/notes/todo.txt` show their contents, `stat /disk/big.bin` gives `file, 100000 bytes`, and `ls /disk/notes` gives `todo.txt`;
  - `cat /disk/DOCS/Deep/PATH.TXT` gives `deep`, and `stat /disk` gives `directory, 10 entries`;
  - `cat` of a missing file is `NotFound`, `write` and `mkdir` on the disk are `Unsupported` (exit 1), and `ls` lists `bin/ disk/`;
  - `exit` returns to the kernel shell.

  Then the host lists the same image with `mkfatdisk --list` (`fatfs`) and finds `/hello.txt 25`, `/big.bin 100000`, `/notes/todo.txt 13`, `/docs/deep/path.txt 5`, the full 70-byte name with 5 bytes, and `/bin/hello`.
- **Existing cases:** all still pass.
  - Every case except `block` and `shell` now boots with the read-only FAT32 volume. Those two keep the writable M13 fixture, where boot reports `/disk: not mounted (Volume(NotBootSector))`.
  - `fs` lists `bin`, `disk`, and `docs` in `/`, and `userland`'s `ls` lists `bin/ disk/ notes/`.
- **Mutation checks** (each reverted; the tests pass again):
  - the mount point's `Busy` guard on `rmdir` removed → `fat` fails at `the mount point cannot be removed`;
  - device failures mapped to `NotFound` instead of `Io` → `fat` fails at `reading an uncached sector from the failed device is Io`;
  - the mount-point redirect removed → `fat` fails at `/disk lists the fixture in disk order`;
  - the end-of-chain check after a file's last cluster removed → `corrupt_chains_are_rejected` fails;
  - a free FAT entry treated as end-of-chain → not caught at first. The tests put the free entry mid-chain, where truncation catches it anyway. Added: free, bad, and reserved values in a file's *last* entry, which now fail `corrupt_chains_are_rejected`;
  - a directory scan that ends quietly at its bound → `oversized_and_inconsistent_metadata_is_rejected` fails;
  - the long-name checksum check removed → `broken_long_names_fall_back_to_short_names` fails;
  - the truncated-disk check removed → `boot_sector_corruption_is_refused` fails;
  - case-sensitive lookup → `lookup_ignores_ascii_case` fails;
  - NT base-lowercase flag ignored → `nt_case_flags_lowercase_short_names` fails;
  - cross-volume renames allowed → `the_mount_point_cannot_be_removed_renamed_or_crossed` fails.
- **Found during development:**
  - **A boot-stack overflow:** the volume handle embedded its 8 KiB sector cache, and debug builds copied it several times into the namespace, double-faulting at mount. The cache now sits on the heap, allocated fallibly at mount.
  - **A quadratic hang:** with index-based `readdir`, a looping directory made listings quadratic in the 65,536-slot FAT limit. Directories are now capped at 4,096 slots and treated as corrupt beyond that (ADR 0017).
- **Layout:** `tools/check-layout.sh` rejected `tools/mkfatdisk/` until §13 and the script were updated together (`system/filesystem/` was already documented).
- `cargo clean`, then `tools/ci.sh all` — exit 0: layout ok, fmt, metadata, 25 clippy runs (the workspace plus all 24 kernel test features), 177 host tests, the release image, and 24/24 QEMU cases. `tools/test-serial.sh --release` — 24/24.
  - After those runs, the block line was changed to report a read-only device (`read-only device` instead of the ID gate's `writable`). This confirmed that QEMU's `readonly=on` makes the device offer `VIRTIO_BLK_F_RO`.
  - `tools/ci.sh all` (24/24, 177 host tests, 25 clippy runs) and the release run (24/24) were then repeated on the final tree.
- **Interactive smoke test** (`tools/run-qemu.sh`, normal image, driven through stdin):
  - in `usermode sh`: `ls /disk` (10 entries), `cat /disk/README.TXT`, `stat /disk/fragmented.bin` (6000 bytes), `ls /disk/docs/deep`, and `exit`;
  - then `devices`, `sector 0` (`eb 58 90 4d 53 57 49 4e 34 2e 31 …`, the FAT boot sector, OEM `MSWIN4.1`), `mem` (563 frames in use, as in M13), and `reboot`.

  No panic.
- **Ubuntu 24.04 container matching the CI runner** (QEMU 8.2.2, source copied without `target/`), on the final tree: `tools/ci.sh all` exit 0 — layout ok, 25 clippy runs, 177 host tests, 24/24 QEMU cases, with the same boot lines (`read-only device`; `/disk: FAT32, 68552 clusters`).
  - An earlier container run, before the display change, also passed 24/24.
  - **Reproducible volume:** the FAT32 image's SHA-256 is `e2cec124…ebe5b0` on both macOS and Linux.
- **Reviewed against `docs/ARCHITECTURE.md`:**
  - §10: the FAT32 backend speaks the `vfs::FileSystem` node protocol, and the mount composite plays the namespace's role; open files are handles, so repeated I/O does no traversal.
  - Like the RAM file system, both are kernel-resident scaffolding (ADR 0013, ADR 0017).

## Changed
- `system/filesystem/fat32/` — new `no_std` crate: boot-sector validation, a FAT-entry classifier, whole-chain validation, bounded directory scans, long names (VFAT) and NT case flags, a heap sector cache with a chain cursor, and `vfs::FileSystem` for reads; 13 host tests on `fatfs`-built images
- `system/filesystem/vfs/src/mount.rs` — new: `Mounted` (a second volume at one directory, with tagged ids); 5 host tests
- `system/filesystem/vfs/src/lib.rs`, `ramfs.rs` — `NodeId` widened to 64 bits; `RamFs` refuses ids with high bits
- `protocols/kernel-abi/src/lib.rs` — `Io` (16) and `Corrupted` (17)
- `tools/mkfatdisk/` — new host tool: deterministic volume build (fixed time and volume ID, programs added by argument) and `--list` through `fatfs`; 3 host tests, including the cross-check with `fat32`
- `tools/mkdatadisk/src/lib.rs` — the `fat` module: the volume's single content description
- `kernel/src/filesystem/mod.rs` — `Namespace` (RAM root plus disk), `BlockDisk`, `mount_disk`, and `disk_usage`
- `kernel/src/boot/mod.rs` — mounts `/disk` after `devices::init`
- `kernel/src/syscall/fs.rs`, `kernel/src/process/loader.rs` — use `Namespace`
- `kernel/src/devices/block.rs` — `faulty_read` also for `test-fat`; the block line reports a read-only device
- `kernel/src/tests/fat.rs`, `tests/mod.rs` — the `fat` case; `Counts` gains disk pins; `disk` runs the shell
- `kernel/src/tests/fs.rs` — `/` lists `disk`
- `kernel/Cargo.toml` — the `fat32` dependency; `test-fat` and `test-disk` features
- `Cargo.toml`, `Cargo.lock` — the new crates; `fatfs` (already locked at 0.3.6) for `mkfatdisk` and the `fat32` tests
- `tools/qemu-env.sh` — `prepare_data_disk fixture|fat`: the FAT volume is built once and attached read-only
- `tools/run-qemu.sh` — boots with the FAT volume
- `tools/test-serial.sh` — `fat` and `disk` cases; a generalized session driver (`drive_session`); the per-case disk choice; `userland` expectations
- `tools/check-layout.sh`, `docs/ARCHITECTURE.md` §13 — `tools/mkfatdisk`, and `fat32` as scaffolding
- `docs/adr/0017-read-only-fat32-at-disk.md` — new
- `docs/invariants.md` — V7–V11 new; A1, A6, and V5 updated
- `README.md` — the volume, `/disk`, the new cases, and the layout
- `docs/status.md` — this ledger

## Decisions
- **Whole-disk FAT32** (no partition table) — [ADR 0017](adr/0017-read-only-fat32-at-disk.md).
- **One fixed mount point (`/disk`)** through a composite `FileSystem`. Node ids carry the volume, so objects and program loading gain file-system identity without ABI changes, and M12's tools work unchanged. The separate-root-handle alternative was rejected (it changes ADR 0015's conventions) — V7.
- **Untrusted metadata:** full boot-sector validation, classified FAT entries, whole-chain checks before data, bounded directories — V8.
- **Read-only:** every mutation `Unsupported`, and the device attached read-only — V9.
- **New ABI errors** `Io` (16) and `Corrupted` (17) — V10.
- **Names:** long names up to 64 bytes, otherwise the 8.3 alias (NT case flags), otherwise hidden; case-insensitive lookup on the disk only — V11.
- **Block cost:** a 16-sector heap cache and a chain cursor; the worst case per `read` syscall is stated in ADR 0017 (3 requests measured).
- **Dependencies:** `fatfs` 0.3.6 (already in the lockfile through `bootloader`), without `chrono`, used only by the host tool `mkfatdisk` and as a dev-dependency of `fat32`'s tests. No new kernel dependencies outside the workspace.

## Known limitations
- The volume is read-only; writes, deletion, and persistence are M15.
- **Fixed shape:** one volume at a fixed mount point; no partitions or general mounts; 512-byte sectors only; directories of at most 4,096 slots; listings in disk order.
- **Not checked:** cross-linked chains, FSInfo, and the second FAT.
- `readdir` and `lookup` rescan the directory (quadratic listings, bounded by the slot cap). A FAT read holds `FS` while waiting for the disk (up to 1 s per request on a failing device).
- Every QEMU case except `block` and `shell` shares one read-only FAT image per run.
- **GitHub CI:** hasn't run M14 yet (not pushed).

## Next milestone
M15 — writable FAT32 and persistence, as specified in `docs/BUILD_SPEC.md`; not started.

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
