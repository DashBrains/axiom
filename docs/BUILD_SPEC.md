# Axiom Build Specification

> **Living document.** This file is the current execution plan after the
> Axiom 0.1.0 release. It is expected to change as milestones are completed
> and implementation evidence changes the plan. Milestones may be split,
> reordered, tightened, added, or removed. Completion is recorded only in
> `docs/status.md`.

The build plan used to reach 0.1.0 is preserved unchanged at
`docs/archive/BUILD_SPEC-0.1.0.md`. Git and the archive preserve history; this
file should describe the plan we intend to execute now.

## Starting point

Axiom 0.1.0 is released (M0–M6). Since then, M7–M13 are complete: the 0.2
horizon is closed, and 0.3 has a user-space shell and tools over an
in-memory file system, plus a VirtIO block device that kernel code can
read and write. The current system provides:

- x86_64 UEFI boot under QEMU q35, with every kernel mapping in the upper
  half and a 1 GiB user window in the lower half;
- serial diagnostics and a kernel shell, which is also the recovery console;
- exception and panic reporting; every exception taken in ring 3 is contained;
- physical-frame allocation with checked reclamation, kernel paging that only
  adds mappings (with the kernel half frozen once processes exist),
  per-process address spaces with W^X user pages, and a fixed 2 MiB heap;
- a 100 Hz PIT timer, a cooperative kernel-task executor, and a preemptive
  round-robin scheduler: the boot context is the kernel thread, and user
  threads are preempted only in ring 3 (never in kernel code or syscalls);
- typed handles with generation, kind, and rights checks, plus cross-table
  delegation, over a reference-counted object arena;
- processes, threads, and address spaces as kernel objects. The kernel and
  user processes can both be parents: user `spawn` loads a program from a
  `File` handle and passes only listed grants, and `wait` blocks on the
  child;
- ring 3 behind an `int 0x80` syscall gate: `write`, `exit`, `close`,
  `duplicate`, `yield`, `read`, `sleep`, nine file syscalls, `spawn`, and
  `wait`, all with validated handles and pointers; x87/SSE disabled in ring 3;
- interrupt-driven serial input, with blocking console `read`;
- an in-kernel VFS (the host-tested `vfs` crate) with one bounded, writable
  RAM file system, reached only through `File` and `Directory` handles;
- a canonical, reproducible boot archive (`initramfs`, packed by
  `mkinitramfs`) whose programs are installed in `/bin` at boot;
- a `no_std` user runtime and the programs `sh`, `ls`, `cat`, `write`,
  `mkdir`, `stat`, `hello`, and `crash`. `usermode sh` in the kernel shell
  starts the user shell, and its `exit` returns;
- bounded PCI discovery, uncached MMIO and permanent DMA windows, and a
  polled VirtIO 1.x block driver bound to a disposable data disk (writes
  only to the disk whose ID is `axiom-data`);
- 156 host tests and 22 deterministic QEMU cases, which also pass in an
  Ubuntu 24.04 container matching the CI runner.

M14 is the next milestone. It is **not implemented**.

## Relationship to other documents

- `docs/ARCHITECTURE.md` is the slower-changing architectural direction.
- `docs/invariants.md` records rules implemented code must preserve.
- `docs/status.md` is the authoritative milestone ledger.
- `docs/adr/` records material design decisions and rejected alternatives.
- `docs/releases/v0.1.0.md` describes the released baseline.

When implementation evidence conflicts with this plan, stop and update the
plan. When the long-term boundary or invariant changes, also update the
architecture or invariants and create an ADR.

## Release horizons

These are planning targets, not promises. Reconfirm each boundary after the
preceding milestone.

| Release | Current proposed outcome | Milestones |
|---|---|---|
| 0.2 | Preemptible user programs loaded from validated ELF images | M7–M10 |
| 0.3 | User shell and tools can edit files that survive reboot | M11–M16 |
| 0.4 | A user program can resolve a name and fetch an HTTP/HTTPS resource | M17–M22 |
| Later | Limited Git fetch/clone built on the filesystem and HTTPS stack | M23 |

The primary path is user mode, then filesystem, then networking. A clone tool
depends on all three and is intentionally last.

## Non-negotiable rules

1. Keep every completed QEMU case and host test green.
2. Implement only one milestone per agent run.
3. Every `unsafe` block has a nearby `SAFETY:` comment naming its invariant.
4. Never trust a user pointer, syscall number, length, handle, ELF field,
   device descriptor, packet field, or on-disk field before validation.
5. User-visible handles resolve only through the calling process's handle
   table. Handle values are identifiers, not secrets.
6. Rights never increase through duplication, transfer, or process creation.
7. Interrupt, exception, panic, and early-boot paths do not allocate or take
   locks that normal code can hold when interrupted.
8. Architecture-specific mechanisms stay under `arch/x86_64` behind narrow
   interfaces.
9. Public ABI layouts, syscall numbers, object kinds, rights, and error codes
   require an ADR to change once consumed by user code.
10. Optimize after a reproducible benchmark. Prefer the simplest mechanism
    whose correctness can be tested.
11. Disk tests use a separate data image. Never use the UEFI boot image as a
    writable test filesystem.
12. No `Co-authored-by` trailers or agent/model attribution in commits.

## Agent workflow

For each milestone, start a fresh coding-agent session with:

```text
Read AGENTS.md, docs/ARCHITECTURE.md, docs/BUILD_SPEC.md,
docs/invariants.md, and docs/status.md. Implement only milestone M<N>.
Confirm its prerequisites, follow its scope and stop conditions, run its
acceptance checks plus all regression checks, update docs/status.md, and do
not start the next milestone.
```

Before editing, the agent must inspect the current repository because code and
tests outrank stale planning text. If prerequisites are missing, mark the
milestone blocked instead of silently implementing multiple milestones.

After an accepted milestone, revise all remaining milestone scopes in this
file before beginning the next one. Remove obsolete planning text; preserve
important reasoning in ADRs and history.

## Regression checks

Every milestone runs the repository's current complete check set. The
canonical command is the same one CI runs:

```sh
tools/ci.sh all
```

It runs:
- `tools/check-layout.sh`: the source layout of `docs/ARCHITECTURE.md` §13,
  and rule 8;
- `cargo fmt --all --check` and `cargo metadata`;
- `cargo clippy --workspace --all-targets -- -D warnings`, repeated for every
  `qemu-test`/`test-*` kernel feature (discovered from
  `kernel/Cargo.toml`);
- `cargo test --workspace --exclude kernel`;
- `tools/build-image.sh --release`, which builds the user programs (always
  release), packs them into the boot archive, and ships it as the ramdisk;
- `tools/test-serial.sh`.

Also run `tools/test-serial.sh --release`, and repeat `tools/ci.sh all` in an
Ubuntu 24.04 container with the CI runner's packages (`qemu-system-x86`,
`ovmf`) before declaring a milestone complete. QEMU versions differ in
exception behavior and in scheduling: the M7 non-canonical-stack check
reports #GP under QEMU 11.1 and #PF under QEMU 8.2, and M10's console-input
race only showed under 8.2.

In addition, boot the normal image with `tools/run-qemu.sh` and drive the shell
through stdin, ending with `reboot`. This is an interactive smoke test, not a
deterministic check. On macOS, also run `tools/ci.sh` locally, because CI only
covers Linux and the scripts must keep working under bash 3.2.

Extend `tools/test-serial.sh`, the README test table, and CI when a milestone
adds a QEMU case. Tests require deterministic timeouts and defined guest exit
paths.

## Engineering notes carried forward

These are hard-won facts from M0–M13. The earlier full list is under "Lessons
carried forward" in `docs/archive/BUILD_SPEC-0.1.0.md`.

- **Adding a QEMU case:**
  1. Add a `test-<name> = ["qemu-test"]` kernel feature and count it in the
     at-most-one check in `kernel/src/tests/mod.rs`.
  2. Success ends in `ExitCode::Success` (status 33). Expected fatal behavior
     ends in the panic path (35). `reboot` exits with 0 under `-no-reboot`.
  3. Add the case to `tools/test-serial.sh` with exact line patterns, and to
     the README table. Interactive steps go in `shell_steps`, or in a step
     list like `userland_steps` that waits for the `axiom> ` or `axiom$ `
     prompt as appropriate (`wait_for_count`).
  4. Assert on counts and exact lines, never on wall-clock time. QEMU's TCG
     clock is emulated, and every image runs with the timer on.
  5. A case that uses the syscall proxy or `counts()` must be added to their
     `cfg(any(...))` lists in `kernel/src/tests/mod.rs`.
  6. Shell prompts end without a newline, so a line printed after one
     starts with the prompt: match `^(axiom[$>] )*…`.
  7. Under `set -euo pipefail`, a pipeline cut short by `head` fails with
     SIGPIPE and silently ends the script: add `|| true` to such command
     substitutions.
- **Serial input:** send input only after the first prompt. COM1
  initialization clears the UART FIFOs.
- **Host scripts:** must run under macOS bash 3.2:
  - no `timeout(1)`, associative arrays, fractional `read -t`, or `source <(…)`;
  - guard empty arrays under `set -u`;
  - use `grep -a` on transcripts.
- **Dead code:** checked on the normal image only; test images allow it
  crate-wide.
- **Shared dependencies:** keep per-package feature unification
  (`.cargo/config.toml`, ADR 0001) so host-only features do not leak into
  the kernel.
- **Mutation checks:** for every invariant-checking test, break the invariant
  once and confirm the test fails, then record it in `status.md`.
- **Fresh-clone check for uncommitted work:** use a scratch-index snapshot
  (`GIT_INDEX_FILE=… git add -A; git write-tree; git commit-tree`), clone into
  a temporary directory, and check it out there.
- **Address layout (ADR 0009):**
  - level-4 entry 0 holds the bootloader's identity-mapped GDT and
    context-switch pages, which are untouched;
  - entry 1 is the user window `[0x80_0000_0000, 0x80_4000_0000)`;
  - entries 256–509 hold the bootloader's dynamic mappings: the kernel image
    at `0xffff_8000_0000_0000`, the stack with its guard, boot info, the
    framebuffer, the physical alias, and the ramdisk;
  - entry 510 holds kernel-managed mappings: the heap at
    `0xffff_ff00_0000_0000`, and the guarded ring-0 entry stack 1 GiB above
    it.
- **Exception handlers:** every user-reachable exception (vectors 0, 1, 3–8,
  10–14, 16, 17, and 19) has a handler. At CPL 3 it is contained; at CPL 0 it
  panics. The `int 0x80` gate is the only DPL-3 gate.
- **QEMU fault differences:** QEMU's TCG does not raise #SS for non-canonical
  stack accesses. The #SS vector is exercised by loading a not-present
  segment into SS, using a descriptor that only the `test-user-negative`
  image adds. Assert containment rather than a specific vector where QEMU
  versions disagree.
- **User test programs:** hand-written user code for QEMU cases lives in
  `ring3::programs` (test kernels only). Real programs are ELF images.
  Several processes coexist, each in its own address space, and their
  threads are scheduled preemptively (M10).
- **Testing syscalls from ring 3:** the embedded `proxy` program makes
  whatever syscall a kernel test posts to a mailbox page in its address
  space (`kernel/src/tests/proxy.rs`). Use it for new syscalls instead of adding
  one assembly program per check: it exercises the real handle table and
  real user pointers.
- **User program builds (ADR 0010, ADR 0014):**
  - A user program is a workspace crate `user-<name>` with `forced-target =
    "x86_64-unknown-none"`, depending on `user-runtime` and defining its
    entry with `user_runtime::main!`.
  - Its own `build.rs` passes `-T link.ld --no-pie -znorelro --strip-all`
    with `rustc-link-arg-bins`, so only that binary becomes an `ET_EXEC`
    and the kernel stays a static PIE. Without `-znorelro`, lld puts a
    RELRO segment on a page shared with `.bss`, which `elf-check` refuses.
    Without `--strip-all`, symbol names hash the checkout path, and the
    archive differs between machines.
  - To ship it, add it to `programs` in `tools/build-image.sh` (archive
    name = crate name without `user-`) and to the README's program table.
  - Programs are always built with the release profile. Debug builds would
    use most of the RAM file system's budget.
  - A crate that only targets bare metal (such as `user-runtime`) needs
    `forced-target` and `test = false`: the host is arm64, and
    `cargo test --workspace` would otherwise build it for the host.
- **Lint the whole workspace:** per-crate clippy runs missed a lint in
  `user-hello` that `tools/ci.sh` caught. Always finish with `tools/ci.sh
  all`.
- **Processes (ADR 0011):**
  - User pages live only in per-process address spaces; the kernel's own
    table never maps them.
  - The kernel half (level-4 entries 256–511) freezes when the first address
    space is created. Any new kernel-managed mapping must go under an existing
    entry, or be mapped at boot before that point (as the ring-0 stack pool
    is).
  - Grants passed to `spawn` arrive in `rdi`, `rsi`, `rdx`, `rcx`, in order.
- **Leak checks:** compare frames in use (not the ever-allocated count), user
  pages, address spaces, live objects by kind, kernel handles, ring-0 stack
  slots, and file-system usage (nodes, data, pins) against a baseline after
  every cycle. `tests::counts` gathers all of them.
- **Scheduling (ADR 0012):**
  - Kernel code, including every syscall, is never preempted (S1). A
    syscall is therefore atomic with respect to other threads, and nothing
    switches while holding a lock. Blocking happens only at explicit points
    (`read`, `sleep`, `yield`), with no lock held.
  - A thread can't free the ring-0 stack it runs on: it finishes, switches
    away, and the kernel thread reaps it.
  - Syscall scratch buffers live on the 16 KiB ring-0 stack. Keep them
    bounded (today: at most two 256-byte paths, or one 1,024-byte transfer).
- **Console input (ADR 0012, amended in M11):** a thread that has blocked in
  a console `read` owns the input until it is reaped or killed. The kernel
  shell reads nothing meanwhile.
- **File system (ADR 0013):**
  - Every path is resolved beneath a `Directory` handle (no ambient root);
    the kernel holds the only root handle and delegates it.
  - `vfs::FileSystem` is the node protocol. Mutating operations default to
    `Unsupported`, so a read-only backend implements only what it has.
  - `RamFs` limits: 128 nodes, 1 MiB of data (half the heap), 512 KiB per
    file, and 64 entries per directory. Paths are at most 256 bytes, names
    64, and depth 16.
  - Every failure is all or nothing, and `RamFs::check` verifies the tree.
    Call it at the end of every file-system test.
- **User programs have no heap.** There is no memory-mapping syscall.
  `shell-core` is allocation-free, and programs use static buffers and a
  16 KiB stack. A program's segments, BSS included, must fit in 48 pages
  (192 KiB; `abi::process::MAX_PROGRAM_PAGES`). Changing that limit changes
  a shared ABI constant (R5, rule 9).
- **User processes (ADR 0015):**
  - Entry: granted handles in `rdi`..`rcx` (by convention slot 0 the
    console, slot 1 the base directory), argument bytes in `r8`/`r9`.
  - A child gets only what its parent lists, and its `Process` handle
    (READ only) cannot be passed on. The child dies with that handle or
    with its parent.
  - The kernel shell's `usermode` child owns console input until reaped,
    and a shell handles one line per poll (C1). Test input ordering
    deterministically, from kernel code with `console::inject_input`,
    not only through the interactive harness: the harness waits for
    prompts, which hides races.
  - Zero-length user buffers are never checked: an empty Rust slice has a
    dangling, non-null pointer.
- **The RAM file system is not empty at boot.** `/bin` holds the programs
  (about 156 KiB of blocks), so tests measure file-system usage relative
  to boot, and listings of `/` include `bin`.
- **Devices (ADR 0016):**
  - Before writing a driver, look at the device as QEMU presents it:
    `(sleep 8; echo "info pci"; sleep 1; echo quit) | qemu-system-x86_64 …
    -monitor stdio` shows each function's address, IDs, and BARs, after
    OVMF has assigned them.
  - Put the driver's logic in a host-tested crate, and test it against a
    simulated device that reads and writes the driver's DMA pages by
    physical address. Test both the success path and the error path of
    each check: a length bound tested only on success missed a real gap in
    M13.
  - Fault injection for QEMU cases lives behind the driver crate's
    `testing` feature, which a kernel test feature enables
    (`test-block = ["qemu-test", "virtio-blk/testing", …]`).
  - Device requests are polled against timer ticks, so they need the timer
    (`devices::init` runs after `arch::start_timer`). A block request can
    stall its caller for up to 1 s.
  - Every QEMU case gets a fresh data disk (`prepare_data_disk` in
    `tools/qemu-env.sh`), so no case depends on another's writes.
  - Frames in use after boot include the block driver's 10 DMA pages and
    the windows' page tables (549 → 563). Leak baselines are taken after
    boot, as before.
- **Run the Linux container check before calling a milestone done.** QEMU
  8.2 (CI) and 11.1 (macOS) schedule differently. The M10 console-input bug
  only showed in the container. The container copies the source without
  `target/` and needs several GB of free disk; M10's first attempt filled
  the Mac's disk. Compare `sha256sum target/initramfs.img` with the macOS
  build: the archive must be identical across hosts.

## Current roadmap

| Milestone | Outcome | State |
|---|---|---|
| M7 | Ring 3, contained faults, and validated `int 0x80` syscalls | Complete (`4122abf`) |
| M8 | Workspace-built static ELF `hello` loaded from ramdisk | Complete (`e92a6ef`) |
| M9 | First-class process/address-space objects and per-process resources | Complete (`fce992f`) |
| M10 | Preemptive user scheduling and blocking waits | Complete (`c8c4b76`) |
| M11 | VFS and writable RAM filesystem with file-handle syscalls | Complete (`0527fad`) |
| M12 | Initramfs userland, program lookup, and user-space shell/tools | Complete (`65df41a`) |
| M13 | PCI discovery, DMA primitives, and VirtIO block device | Complete (`42d3b24`) |
| M14 | Read-only FAT32 on a separate data disk | Not started |
| M15 | Writable FAT32 with persistence and recovery rules | Not started |
| M16 | User-space text editor | Not started |
| M17 | VirtIO network device and bounded packet buffers | Not started |
| M18 | Ethernet, ARP, IPv4, and ICMP (`ping`) | Not started |
| M19 | UDP, DHCP, and DNS | Not started |
| M20 | TCP client | Not started |
| M21 | HTTP client and curl-like user program | Not started |
| M22 | TLS, certificate validation, and HTTPS | Not started |
| M23 | Limited Git smart-HTTP clone | Not started |

---

## Completed since 0.1.0

The original instructions are in Git history: M7 and M8 in
`git show 05bd6e2:docs/BUILD_SPEC.md`, M9 in
`git show 41cdb2f:docs/BUILD_SPEC.md`, M10 and M11 in
`git show bd1b31a:docs/BUILD_SPEC.md`, M12 in
`git show 4518a7c:docs/BUILD_SPEC.md`, M13 in
`git show 68bdf96:docs/BUILD_SPEC.md`, and M0–M6 in
`docs/archive/BUILD_SPEC-0.1.0.md`.

| Milestone | Result | Record |
|---|---|---|
| M7 — ring 3 and syscalls | Upper-half kernel layout; user window in level-4 entry 1; ring-3 GDT segments and a guarded `RSP0` stack; `int 0x80` trap gate (`write`, `exit`); validated handles and pointers; every CPL-3 exception contained; per-context handle table fed by `delegate_to`; QEMU cases `user` and `user-negative` | ADR 0009, invariants U1–U9, I8 |
| M8 — static ELF program | `user-hello` (static `ET_EXEC` at `0x80_1000_0000`) shipped as the ramdisk; `elf-check` validator (24 host tests); validate-then-map loader with R/RX/RW page kinds and zeroed BSS; `usermode` runs the ELF; QEMU cases `elf` and `elf-malformed` | ADR 0010, invariants U10–U12 |
| M9 — processes and address spaces | Checked frame free list and frames-in-use accounting; per-process level-4 tables sharing a frozen kernel half; `object-arena` (reference-counted, generation-checked `ObjectId`s); `spawn`/`wait`/`close` with the kernel as parent (grants passed as entry arguments); pool of 8 guarded ring-0 stacks; `close`/`duplicate`/`yield` syscalls; QEMU cases `process` (50 leak-free cycles) and `handles` | ADR 0011, invariants F2/F4/F6, P6/P7, O1–O5 |
| M10 — preemptive scheduling | Per-thread kernel contexts on each ring-0 stack; the boot context as the kernel thread; ring-3-only preemption; deferred reaping; kill; `process::start` and non-blocking `try_wait` (the shell's `usermode` no longer blocks); COM1 receive interrupt into a 256-byte ring; `read` (6) and `sleep` (7) block, `yield` (5) yields; x87/SSE disabled for ring 3; QEMU cases `sched` and `input` | ADR 0012, invariants S1–S7, C1, I1 |
| M11 — VFS and RAM file system | `vfs` crate (`FileSystem` node protocol, path normalization, namespace functions, `OpenFile`, bounded `RamFs`; 22 host tests); `File` and `Directory` kinds; error codes 7–14; syscalls 8–16, with `read`/`write` on files; a root directory boot handle; heap 256 KiB → 2 MiB; the syscall proxy; QEMU cases `fs` and `fs-negative` (67 checks). Also fixed M10's console-input ownership (found in the Linux container) | ADR 0013 (ADR 0012 amended), invariants V1–V6 |
| M13 — PCI, DMA, VirtIO block | `pci` crate (bounded enumeration, BARs, capabilities; 7 host tests) with configuration mechanism #1 under `arch`; uncached MMIO window refusing RAM; permanent DMA window; `virtio-blk` crate (modern transport, split queue, validated completions, reset on timeout or malformed completion; 12 host tests against a simulated device); `kernel/src/devices` (boot scan, binding, polled `read`/`write`/`flush`, `axiom-data` write gate); `mkdatadisk` fixture disk attached fresh per run; shell `devices` and `sector`; QEMU case `block` (46 checks) | ADR 0016, invariants D1–D5 |
| M12 — userland and user shell | Canonical `initramfs` archive and `mkinitramfs` packer (11 host tests), installed in `/bin` at boot; user `spawn` (17) and `wait` (18) from a `File` handle, `InvalidImage` (15); entry arguments in `r8`/`r9`; `user-runtime` and programs `sh`, `ls`, `cat`, `write`, `mkdir`, `stat`, `hello`, `crash`; `shell-core` quit, fallback, and one line per poll; `usermode <program> [args]` with a foreground child owning input; QEMU cases `spawn` (45 checks) and `userland` (interactive acceptance) | ADR 0014, ADR 0015, invariants R1–R5 |

What M14 inherits, which its plan below accounts for:
- **The block API is kernel-only and polled.**
  - `devices::block::{read, write, flush}` take whole 512-byte sectors, at
    most 64 per call, under the `BLOCK` lock.
  - A request polls for up to 100 ticks (1 s) and stalls its caller
    meanwhile. Nothing else runs, since kernel code and syscalls are never
    preempted (S1).
  - A timeout or malformed completion resets the device; requests then fail
    with `Failed` until `reinitialize`.
- **Locks.** A file-system backend would call the block layer while holding
  `FS`. That order (`FS`, then `BLOCK`) is safe as long as `BLOCK` never
  takes `FS`. The cost is latency: a syscall that misses a cache waits for
  the disk. Bound the block requests per syscall (cache the FAT and
  directory sectors it needs), and document the worst case.
- **The data disk is a 1 MiB fixture.**
  - `tools/mkdatadisk` writes a header, a per-sector pattern, and a scratch
    area, and its library is the `block` case's expected data. That case
    should keep its fixture: give it its own image, rather than reshaping it
    into a file system.
  - Writes are gated on the device ID `axiom-data`, which the runners set.
- **Every QEMU case gets a fresh disk.** `prepare_data_disk` regenerates
  the image for each case. A FAT32 image of at least 65,525 clusters (about
  33 MiB with 512-byte clusters) for each of 22+ cases is slow and
  wasteful. Build it once per run and attach it read-only (or with QEMU's
  `snapshot=on`) to the cases that only read.
- **No file-system identity.** `File` and `Directory` objects hold a
  `NodeId` into the one global `RamFs`, and `loader::read_program` reads a
  `RamFs` node. The `FileSystem` trait has no I/O error.
- **User programs reach files through one base directory.** `sh` passes its
  base directory (slot 1) to every program, and they resolve paths beneath
  it (ADR 0015).

---

## M14 — read-only FAT32 data filesystem

### Prerequisite

M13's `block` case passes on macOS and in the Linux container, and the
kernel reads the separate data disk.

### Scope

- Parse MBR/GPT only as needed for the controlled test image, or use a
  documented whole-disk FAT32 volume; choose in an ADR.
- Validate FAT32 boot sector, geometry, FAT chains, directory entries, sizes,
  cluster arithmetic, loops, and all disk bounds.
- **Reaching the volume through the VFS.** M11 has exactly one file system:
  `File` and `Directory` objects hold a `NodeId` into the global `RamFs`,
  and `loader::read_program` reads a `RamFs` node. M14 has to add
  file-system identity to those objects and to program loading, plus a
  minimal way to reach a second volume. Record the choice in an ADR;
  general mounts stay out of scope.
  - *A single fixed mount point* (for example `/disk`, resolved by the
    namespace walk) works with M12's tools unchanged: `sh` passes one base
    directory, and every tool resolves paths beneath it.
  - *A separate root `Directory` handle* for the volume keeps each file
    system a separate capability, but `sh` and the kernel shell would need
    a way to pass it (a third grant, or a base-directory switch). That
    touches the ABI conventions of ADR 0015.
- Implement FAT32 as a read-only `vfs::FileSystem` backend. The mutating
  operations keep returning `Unsupported`.
- **Device errors:** `FileSystem` operations can't yet report an I/O
  failure. Add an explicit error code (ABI ADR) instead of mapping device
  errors to an unrelated one.
- **Name limits:** VFS names are at most 64 bytes, while long file names
  reach 255 UTF-16 units. Decide whether longer names are rejected or
  hidden, and test it.
- Support root/subdirectories, short names, regular-file reads, seek, stat,
  and readdir. Long-file-name support may be deferred if explicitly rejected.
- **Name case policy:** decide it in the ADR, because M15 and M16 depend on it.
  A lowercase name such as `hello.txt` survives only through long-file-name
  entries or the NT lowercase flags in the directory entry. Otherwise the host
  sees `HELLO.TXT`.
- **Test image.** Create it deterministically with a repository-owned host
  tool (extend `tools/mkdatadisk`, or add a sibling), not an undocumented
  host dependency.
  - The `fatfs` crate is already in the lockfile (through `bootloader`) and
    can build it. It stamps times and a volume ID, so use a fixed time
    provider and volume ID, and check that two builds are byte-identical
    (as for the boot archive).
  - FAT32 needs at least 65,525 clusters, which sets the minimum image
    size; attach it as described in "What M14 inherits".
  - Keep the `block` case on its own fixture image.
- **Block access.** Read through `devices::block` with a small, bounded
  sector cache (FAT and directory sectors). State the worst-case number of
  block requests per syscall. Never hold `BLOCK` while taking `FS`.

### Acceptance

- M12's `ls`, `cat`, and `stat` operate on known files from the data image,
  through `sh`.
- Reads spanning clusters return exact bytes.
- Corrupt FAT chains, invalid clusters, loops, truncation, and oversized
  metadata are rejected without panic or out-of-bounds I/O.
- The host can inspect the same image and see the expected content.

### Stop before

Any filesystem write, deletion, repair, journaling, or using the boot volume.

---

## M15 — writable FAT32 and persistence

### Prerequisite

M14 read-only mounting and corruption tests pass.

### Scope

Implement writes incrementally:

1. overwrite bytes without changing file size;
2. extend an existing file and update its cluster chain;
3. create a file;
4. truncate and delete a file;
5. create a directory;
6. flush all metadata and data in a documented order.

**Harness.** `tools/test-serial.sh` boots each case once, and gives each a
fresh data disk, so it cannot test persistence yet. Extend it with
multi-boot cases that run two or more QEMU boots in sequence against the
same data-disk image (created once for the case, never regenerated between
its boots), checking each boot's transcript. Build on the `userland` driver (step lists that wait for
`axiom> ` or `axiom$ ` prompts). M16 reuses this.

**Flushing.** Decide when data reaches the disk, and record it in an ADR:
- on close, on an explicit flush, or both;
- whether the kernel shell's `reboot` flushes first;
- what a user program can rely on after `write` returns.

`devices::block::flush` already sends VirtIO flushes (the data disk offers
`VIRTIO_BLK_F_FLUSH`). An explicit flush is a new syscall (rule 9). Writes
reach only the disk with the `axiom-data` ID (D5). Tools for deleting files
(`rm`, `rmdir`) are small `user-runtime` programs if the scenario needs
them.

Define partial-write, disk-full, flush-failure, and unclean-shutdown behavior.
FAT32 is a bootstrap format and is not claimed to provide crash-atomic updates.
On detected inconsistency, prefer refusing writes or mounting read-only over
guessing repairs.

### Acceptance

The automated persistence scenario creates `/notes/hello.txt`, writes content,
flushes, reboots, remounts, and reads identical content. Host inspection sees
the same file. Disk-full and injected I/O failures leave the volume mountable
or produce a documented safe refusal.

### Stop before

Journaling, snapshots, permissions, mmap, concurrent writers to one file, or a
new native on-disk format.

---

## M16 — user-space text editor

### Prerequisite

M15 persistence is reliable and available through user file handles.

### Scope

- Add a small user-space editor, not a kernel command.
- Separate terminal input/ANSI rendering, text-buffer operations, and file I/O
  into testable modules. Console `read` returns raw bytes with no echo. The
  editor owns the input while it runs (ADR 0012), and must hand it back to
  `sh` cleanly on exit.
- User programs have no heap, so the text buffer is a fixed static region.
  It counts against the 48-page program limit (R5), which leaves at most
  about 150 KiB for the buffer, unless a reviewed user memory syscall or
  an ABI change to the limit comes first.
- Console input arrives as raw bytes (arrow keys as escape sequences)
  through a 255-byte ring that drops overflow. Parse escape sequences
  robustly. Pasted text beyond the ring is lost; document or bound it.
- Support opening or creating one file, insertion, backspace/delete, newline,
  cursor movement, save, save-as, quit, and a dirty-buffer warning.
- Enforce an explicit maximum file/buffer size and report allocation or disk
  errors without losing the original file.
- Save through a temporary file plus rename only if the filesystem implements
  those semantics safely; otherwise document the weaker FAT32 save behavior.

### Acceptance

- Scripted terminal input opens, edits, saves, reopens, and verifies content.
- Reboot preserves the edit.
- Quitting with unsaved changes requires an explicit second action.
- Oversized input and storage failure do not corrupt memory or silently report
  success.

### Stop before

Multiple buffers, syntax highlighting, Unicode grapheme editing, undo history,
plugins, or a GUI.

---

## M17 — VirtIO network device and packet buffers

### Prerequisite

M16 completes the persistent-files release horizon. Reconfirm the networking
roadmap before starting.

### Scope

- Reuse M13's PCI discovery, MMIO, and DMA primitives. Factor the VirtIO
  transport and split virtqueue out of `virtio-blk` into a shared crate
  rather than copying them.
- The block driver keeps one request in flight. A network device needs many
  receive buffers posted at once and transmit completions out of order, so
  the shared virtqueue must track several chains.
- With no device interrupts, decide who polls the receive queue and how
  often (a kernel task on timer ticks, for example), and bound the work per
  poll. The DMA window holds 256 pages; size the buffer pools against it,
  or grow it deliberately.
- Implement one VirtIO network device supported by the CI QEMU version.
- Add bounded RX/TX buffer pools with explicit device/kernel ownership.
- Validate descriptor lengths and device-written metadata before use.
- Add deterministic QEMU network configuration isolated from the public
  Internet for tests. Record the topology for M17–M22 in an ADR, covering the
  peer for raw frames, the ICMP target, the DHCP server, a controlled DNS
  server, and the HTTP/TLS test servers. The candidates are QEMU user
  networking with `guestfwd`/`hostfwd` to repository-owned host-side test
  servers, or a socket netdev to a second QEMU peer. Every piece must run
  identically on macOS and Linux CI without root.

### Acceptance

- Transmit and receive known Ethernet frames against a controlled test peer.
- Buffer exhaustion drops or backpressures according to a documented policy.
- Malformed completions and oversized frames are rejected without memory
  corruption.

### Stop before

IP, sockets, DHCP, DNS, TCP, TLS, bridging, or real NIC drivers.

---

## M18 — Ethernet, ARP, IPv4, and ICMP

### Prerequisite

M17 reliably exchanges raw frames.

### Scope

- Ethernet II framing and ethertype dispatch.
- ARP cache with bounded entries, expiry, request coalescing, and validation.
- IPv4 parsing/serialization with checksum validation, length checks, TTL, and
  a deliberately limited fragmentation policy (initially reject fragments).
- ICMP echo request/reply and a user-space `ping` tool. It needs a network
  capability as a handle. `sh` passes only the console and its base
  directory today (ADR 0015), so decide how a network handle reaches it:
  a third grant from `usermode`/`sh`, or a service handle.
- Static address configuration for deterministic tests.

### Acceptance

`ping` reaches a controlled QEMU peer; ARP resolution is observed; malformed
frames, bad checksums, fragments, and oversized lengths are safely rejected.

### Stop before

IPv6, routing, UDP, DHCP, DNS, TCP, firewalling, or raw-socket exposure.

---

## M19 — UDP, DHCP, and DNS

### Prerequisite

M18 IPv4 and ICMP tests pass.

### Scope

- Bounded UDP endpoints and receive queues.
- DHCP client with timeouts, retransmission bounds, and lease state.
- DNS client supporting A records, transaction validation, compression-pointer
  loop prevention, response bounds, and TTL-based cache expiry.
- User-facing commands for address/status and name lookup.

### Acceptance

The guest acquires an address from the controlled QEMU environment, resolves a
known test hostname, and rejects mismatched, truncated, cyclic, and oversized
DNS responses without panic.

QEMU user networking's built-in DNS forwards to the host's real resolver, so
it is not hermetic. Test resolution goes to the controlled DNS server from the
M17 topology ADR, which also has to produce the malformed responses.

### Stop before

IPv6, multicast APIs, TCP, general socket compatibility, mDNS, or DNSSEC.

---

## M20 — TCP client

### Prerequisite

M19 provides stable IP configuration and DNS.

### Scope

Implement a client-focused bounded TCP state machine:

- active open and close;
- sequence/window validation;
- retransmission with bounded timers/retries;
- ordered receive buffering;
- MSS negotiation sufficient for the controlled environment;
- application backpressure and cancellation.

Start with one or a very small bounded number of connections. Do not promise
full RFC coverage.

### Acceptance

- Connect to a controlled server, exchange payload larger than one segment,
  close cleanly, and recover from an injected lost packet.
- Invalid sequence numbers, resets, timeouts, and buffer exhaustion produce
  deterministic errors rather than hangs.

### Stop before

TCP server/listen, congestion-control breadth, IPv6, POSIX sockets, TLS, or HTTP.

---

## M21 — HTTP client and curl-like program

### Prerequisite

M20 TCP client tests pass.

### Scope

- Implement bounded HTTP/1.1 client parsing: status line, headers, content
  length, chunked transfer, connection close, limits, and cancellation.
- Add a user-space `fetch` or `curl`-like program for `http://` URLs.
- Stream response data to stdout or a file handle; do not require buffering the
  entire body.
- Reject unsupported redirects initially or follow a small bounded number.

### Acceptance

- Fetch known small and multi-segment resources from a controlled server.
- Save a response to the persistent filesystem and verify its bytes.
- Reject oversized headers, invalid chunk framing, conflicting lengths, and
  response timeout safely.

### Stop before

HTTPS, cookies, compression, authentication, proxying, HTTP/2, or claiming
general curl compatibility.

---

## M22 — TLS and HTTPS

### Prerequisite

M21 HTTP is stable and filesystem-backed configuration is available.

### Scope

- **Wall-clock time:** certificate validity checks need real time, and Axiom
  only counts ticks since boot. Add a reviewed source first: the CMOS
  real-time clock through port I/O, or a network time source. Document its
  trust and accuracy limits.
- **Memory:** a TLS stack and certificate parsing run in user space, which
  has no heap today, and a program is limited to 48 pages (192 KiB)
  including BSS (R5). Plan a reviewed user memory mechanism (or a static
  arena of explicit size) before this milestone. The kernel heap is 2 MiB,
  and half of it is the RAM file system's budget. Enforce per-connection
  limits either way.
- Prefer a small audited `no_std`-compatible TLS implementation only after a
  dependency/security review; do not improvise cryptography.
- Provide entropy through an explicitly reviewed platform mechanism, for
  example RDRAND or a VirtIO RNG device.
- Validate hostname, certificate chain, validity period, signature algorithm,
  and trust anchor. Store trust anchors as a versioned system resource.
- Extend the curl-like tool to `https://` while retaining strict size and
  timeout limits.

### Acceptance

- Connect to a controlled valid TLS server and fetch an HTTPS resource.
- Reject wrong hostname, expired/not-yet-valid certificate, unknown issuer,
  invalid signature, and protocol downgrade.
- Record the exact supported TLS versions and algorithms.

### Stop before

Client certificates, broad cipher compatibility, QUIC, HTTP/2, browser PKI
features, or production-security claims.

---

## M23 — limited Git smart-HTTP clone

### Prerequisite

Persistent filesystem, DNS, TCP, HTTPS, and streaming file writes are stable.
Reconfirm that this milestone is still worth implementing rather than porting
an existing user-space Git implementation.

### Scope

Implement a deliberately limited clone path:

- HTTPS smart protocol discovery and one fetch negotiation path;
- one branch and one remote;
- SHA-1 repositories only initially, explicitly rejecting unsupported object
  formats;
- pkt-line framing and strict response limits;
- packfile receipt, checksum verification, object decompression, delta bounds,
  object database creation, refs, and working-tree checkout;
- no credentials, pushes, submodules, LFS, hooks, partial clone, or alternates.

Treat all repository names, paths, pack offsets, sizes, deltas, and compressed
data as hostile input.

### Acceptance

- Clone a small controlled repository over HTTPS onto the Axiom data disk.
- Reboot and verify refs, objects, and working-tree file contents.
- Reject truncated/corrupt packfiles, hash mismatch, path traversal, excessive
  object sizes, and unsupported capabilities without leaving a falsely
  successful checkout.

### Stop before

Push, authentication, arbitrary public-repository compatibility, submodules,
LFS, hooks, merge, rebase, or claiming full Git compatibility.

---

## Planning notes

### Why filesystem precedes networking

Filesystem work creates visible utility sooner and is required by the editor,
TLS trust store, downloaded files, and clone. Networking also depends on new
PCI/DMA/driver infrastructure and a long protocol stack. The block-device path
reuses the same PCI/DMA foundation with fewer protocols, making it the safer
first hardware expansion.

### Kernel-resident VFS is temporary

M11 implemented the VFS and the RAM file system in the kernel to establish
semantics and a useful vertical slice (ADR 0013). The `vfs::FileSystem` node
protocol and the namespace functions are the seam for moving them behind
channel IPC later. Do not call Axiom a microkernel while these components
remain kernel resident.

### Drivers and the network stack are also kernel-resident for now

The VirtIO drivers (M13, M17) and the network stack up to TCP (M18–M20) are
also in-kernel prototype scaffolding. `ARCHITECTURE.md` §10–§11 place
drivers, filesystems, and networking in isolated services once the primitives
exist.

Protocol parsing above TCP belongs in user space from the start: the HTTP
client (M21), TLS and certificate validation (M22), and the Git client (M23)
are user-space libraries and programs. The kernel's exposure ends at the TCP
client interface.

### Open question: IPC before networking

No milestone in M7–M23 introduces channel IPC. As written, 0.4 ends with the
VFS, FAT32, block and network drivers, and TCP all in the kernel. Decide at the
post-M16 revision whether a channel-IPC milestone, and moving at least one
component behind it, should precede M17. That would keep the architecture
honest before the largest kernel-resident subsystem (networking) lands.

### FAT32 is a bootstrap format

FAT32 is chosen for host interoperability and inspectable test images, not as
the final Axiom filesystem. Its weak crash behavior must be documented. A
future native filesystem decision requires a separate design and ADR.

### Scope guardrail

The table is a horizon, not a commitment to implement M7–M23 unchanged. After
every accepted milestone, rewrite the remaining plan around the evidence. In
particular, split any milestone whose implementation cannot remain reviewable
and independently testable.
