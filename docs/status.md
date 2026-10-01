# Axiom status

## Current milestone
M13 — PCI, DMA, and VirtIO block device: complete

## Verified
- **Prerequisites** (on `68bdf96`): `docs/status.md` recorded M12 complete. That exact tree passed `tools/ci.sh all` on macOS and in the Ubuntu 24.04 container (verified for the source-layout change): 21/21 QEMU cases, including M12's `spawn` and `userland`.
- **QEMU device layout, observed first:** under QEMU 11.1 with `-device virtio-blk-pci,…,disable-legacy=on`, the QEMU monitor's `info pci` showed the disk as `1af4:1042` at `00:03.0`, with a 64-bit prefetchable BAR4 of 16 KiB at `0xc0_0000_0000`. The boot disk is on the AHCI controller `00:1f.2` (class 01.06).
- `cargo test --workspace --exclude kernel` — pass, 156 host tests: the previous 135, plus `pci` 7, `virtio-blk` 12, and `mkdatadisk` 2 (all new).
  - **`pci`:**
    - enumeration in order, honoring the multi-function bit and stopping at the buffer, with exactly 256 × 32 reads on an empty bus;
    - I/O, 32-bit, and 64-bit prefetchable BARs decoded, with every BAR and the command register restored and decoding off during each probe;
    - reserved types, a 64-bit BAR in slot 5, and overflowing ranges rejected;
    - capability walks cut at 48 on a cycle, ending at a pointer below 0x40, and skipped when the status bit is clear;
    - narrow reads.
  - **`virtio-blk`**, against a simulated device that reads and writes the driver's pages by "physical" address:
    - negotiation accepts only VERSION_1, FLUSH, and RO;
    - the queue is sized to 64, or the largest power of two below the device maximum;
    - read, write, flush, and device ID round trips, including the 64-sector maximum across all 8 bounce pages and the last sector;
    - range and length refusals reach no device;
    - a read-only device refuses writes, and a flushless one refuses flushes;
    - device `IOERR`/`UNSUPP`, including the device's own range check and an unknown type, leave the driver usable;
    - malformed completions (wrong ID, length too long, too short, or zero, a doubled index, a bad or missing status, an over-long length on an error) each reset the device and fail until re-initialized;
    - a silent device times out at the deadline and is reset;
    - both injected faults work;
    - ring indices wrap past 65,535;
    - setup failures (legacy-only, features refused, no queue, a queue too small for a chain, a stuck reset, torn configuration) set `FAILED`;
    - short common or notify regions are refused;
    - capability parsing and region bounds are checked.
  - **`mkdatadisk`:** every data sector is distinct and numbered; the header and scratch area are checked.
- `tools/test-serial.sh block` — pass (33), 46 checks against the real device:
  - **binding:**
    - the bound function is `1af4:1042`, the AHCI controller is not, and there is exactly one virtio-blk function;
    - the device is writable (ID `axiom-data`), and its capacity is 2048;
    - other IDs are not the data disk;
    - with the gate forced off, a write is `NotWritable` and never reaches the device;
    - mapping a usable RAM page, a misaligned range, or an overflowing range as MMIO is refused, and maps nothing;
    - sector 0 is the fixture header, not a boot sector.
  - **reads:** sectors 1, 2, 1000, and 2031, plus a 64-sector read across every bounce page and an 11-sector read, all match the fixture.
  - **writes:** the zeroed scratch sector is written, flushed, and reread identically; a 4-sector write rereads identically, and its neighbours and the fixture data are untouched.
  - **refusals:** reading at the capacity, past the end, or at an overflowing sector number; writing past the end; an empty, partial, or 65-sector buffer. None reach the device (the request count is unchanged).
  - **faults:**
    - the device reports IOERR (a read past its end) and UNSUPP (type `0x7777`), and the driver stays usable;
    - a request the device never sees times out within 100–120 ticks, the timer keeps running, the reset device refuses requests and `info` reports it, and after `reinitialize` reads are correct;
    - a bogus completion is `Malformed(UsedId)`, and recovery works the same way;
    - the earlier write survived the resets.
  - **memory:** frames in use and heap usage are unchanged across every request.

  The boot line reports `virtio-blk at 00:03.0, 2048 sectors, id "axiom-data", writable, flush, queue 64, 1 requests`.
- **Existing cases:** all still pass, each with its own fresh data disk attached.
  - `shell` runs `devices`: 7 PCI functions, the virtio-blk one as `1af4:1042 class 01.00`, the block line, and 4 MMIO plus 10 DMA pages.
  - It also runs `sector 1`, which shows the fixture's first 16 bytes, `sector 99999` (`Driver(OutOfRange)`), and `sector x` (usage).
  - The help line lists the two new commands.
- **Mutation checks** (each reverted; the tests pass again):
  - the kernel's write gate removed → `block` fails at `a device that is not the data disk refuses writes`;
  - MMIO's RAM-overlap check removed → `block` fails at `mapping RAM as device memory is refused`;
  - the tick deadline removed (only the poll backstop left) → `block` runs past its 60 s limit (`QEMU did not exit within 60s`), stuck in the lost-notification test;
  - no reset on timeout → `block` fails at `a reset device refuses requests`;
  - the 48-entry capability bound replaced by the buffer size → `capability_walks_are_bounded_and_aligned` fails;
  - the command register not restored after BAR sizing → `bars_decode_and_restore_state` fails;
  - the used-length upper bound removed → not caught at first. That exposed a gap: an error completion with an over-long length. Added to the simulator and test, it now fails `malformed_completions_reset_the_device_until_reinitialized`;
  - the used-index check weakened → the same test fails;
  - no reset on a malformed completion → the same test fails;
  - the minimum queue size for a full chain lowered → `setup_failures_are_reported_and_marked_failed` fails.
- **Layout:** `tools/check-layout.sh` rejected `kernel/src/devices/` and `tools/mkdatadisk/` until §13 and the script were updated together, then passed.
- `cargo clean`, then `tools/ci.sh all` — exit 0: layout ok, fmt, metadata, 23 clippy runs with `-D warnings` (the workspace plus all 22 kernel test features), 156 host tests, the release image, and 22/22 QEMU cases. `tools/test-serial.sh --release` — 22/22. (Both runs are on the final tree, after the mutation-driven test additions.)
- **Interactive smoke test** (`tools/run-qemu.sh`, normal image, driven through stdin):
  - `devices` lists the 7 functions and the block device;
  - `sector 0` shows `41 58 49 4f 4d 2d 44 41 54 41 2d 44 49 53 4b 00` (`AXIOM-DATA-DISK`), `sector 2047` shows zeros, and `sector 5000` gives `Driver(OutOfRange)`;
  - `mem` shows 563 frames in use, against 549 before `devices::init`: the 10 permanent DMA pages plus 4 page-table frames for the two new windows;
  - `usermode sh`, `ls /bin`, `exit`, and `reboot` work.

  No panic.
- **Ubuntu 24.04 container matching the CI runner** (QEMU 8.2.2, source copied without `target/`): `tools/ci.sh all` exit 0 — layout ok, 23 clippy runs, 156 host tests, 22/22 QEMU cases, including `block` (46 checks). QEMU 8.2 places the device the same way (`00:03.0`, `1af4:1042`), and `devices` lists the same 7 functions.
- **Reviewed against `docs/ARCHITECTURE.md`:**
  - §11: drivers are meant to be services. PCI discovery and the driver are host-tested libraries in `system/device-manager` and `drivers/storage`, linked into the kernel as scaffolding (recorded in §13 and ADR 0016), with the kernel's part limited to configuration access, memory, and a clock.
  - §15: the device reaches only driver-owned DMA pages, and its responses are validated.

## Changed
- `system/device-manager/pci/` — new `no_std` crate: `ConfigSpace`, `enumerate`, `bar`, `capabilities`, and command helpers; 7 host tests
- `drivers/storage/virtio-blk/` — new `no_std` crate: modern transport over `Registers`, capability parsing, a split virtqueue, `read`/`write`/`flush`/`device_id`, validated completions, reset on timeout or malformed completion, and `testing`-feature fault injection; 12 host tests with a simulated device
- `tools/mkdatadisk/` — new host tool plus a `no_std` fixture library (header, per-sector pattern, scratch area, serial); 2 host tests
- `kernel/src/arch/x86_64/pci_config.rs` — new: configuration mechanism #1
- `kernel/src/arch/x86_64/port.rs` — `outl` for every build; new `inl`
- `kernel/src/arch/x86_64/paging.rs` — `map_mmio_page` (uncached, no `Frame` token)
- `kernel/src/arch/mod.rs`, `arch/x86_64/mod.rs` — export `PciConfig`
- `kernel/src/memory/mmio.rs`, `memory/dma.rs` — new: the MMIO and DMA windows
- `kernel/src/memory/mod.rs` — `NotDeviceMemory` and `WindowFull` errors; `mmio_pages` and `dma_pages` stats
- `kernel/src/devices/mod.rs`, `devices/block.rs` — new subsystem: the PCI scan, block binding (capability regions, BAR mapping, DMA pages, ID-based write gate), and the polled `read`/`write`/`flush`/`reinitialize` API; test-only `raw_read`, `faulty_read`, and `set_writable`
- `kernel/src/boot/mod.rs`, `kernel/src/main.rs` — `devices::init` after the timer starts
- `kernel/src/console/shell.rs` — `devices` and `sector` commands
- `kernel/src/tests/block.rs`, `tests/mod.rs` — the `block` case
- `kernel/Cargo.toml` — `pci`, `virtio-blk`, optional `mkdatadisk`; the `test-block` feature
- `Cargo.toml`, `Cargo.lock` — the three new crates
- `tools/qemu-env.sh` — `prepare_data_disk` (fresh disk, boot-image refusal, VirtIO arguments)
- `tools/run-qemu.sh`, `tools/test-serial.sh` — attach the data disk; the `block` case; `shell` steps and expectations
- `tools/check-layout.sh`, `docs/ARCHITECTURE.md` §13 — the `devices` kernel subsystem, the `mkdatadisk` tool, and the scaffolding note
- `docs/adr/0016-pci-dma-and-virtio-block.md` — new
- `docs/invariants.md` — D1–D5 new; P4, A1, and A6 updated
- `README.md` — the data disk, new commands, the `block` case, and the layout
- `docs/status.md` — this ledger

## Decisions
- **Transport:** modern VirtIO 1.x over PCI (MMIO capability regions), with all queue parts in one page; no contiguous allocator needed. Legacy I/O-port VirtIO was rejected — [ADR 0016](adr/0016-pci-dma-and-virtio-block.md).
- **Device memory:** uncached, permanent mappings in an entry-510 window; RAM is refused, and every access is bounds-checked — D1.
- **DMA:** permanent, driver-owned pages in their own window, used as bounce buffers; the physical alias is never handed out — D2.
- **Untrusted devices:** bounded PCI walks, validated completions, and a reset on any violation or timeout — D3.
- **Polling, no interrupts:** 100-tick timeouts, with a backstop — D4.
- **Never the boot disk:** bind only modern virtio-blk; writes only with the `axiom-data` ID; fresh per-run disks — D5.
- **Placement:** PCI logic in `system/device-manager/pci` and the driver in `drivers/storage/virtio-blk`, as scaffolding linked into the kernel; kernel glue in a new `kernel/src/devices/` subsystem (§13 updated).
- **Dependencies:** no external dependencies added (3 in-workspace crates).

## Known limitations
- One block device, one request in flight, transfers of at most 64 sectors, and no interrupts. A request can stall the calling kernel context for up to 1 s.
- No user-space access to the disk yet (M14); the kernel shell can only read sectors.
- The data disk is a 1 MiB fixture; M14 needs a FAT32 image (at least 65,525 clusters).
- The MMIO and DMA windows are permanent and bounded (16,384 and 256 pages).
- **GitHub CI:** hasn't run M10–M13 yet (not pushed).

## Next milestone
M14 — read-only FAT32 data filesystem, as specified in `docs/BUILD_SPEC.md`; not started.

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
