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

Axiom 0.1.0 is released (M0–M6). Since then, M7–M17 are complete: the 0.2
and 0.3 horizons are closed, and 0.4 has begun with channel IPC. A user-space shell, tools, and a full-screen
editor work over an in-memory file system and a writable FAT32 volume from
a VirtIO data disk, mounted at `/disk`, whose contents survive reboot. The
current system provides:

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
  `duplicate`, `yield`, `read`, `sleep`, nine file syscalls, `spawn`,
  `wait`, `sync`, and `channel`, `send`, and `receive`, all with validated
  handles and pointers; x87/SSE disabled in ring 3;
- interrupt-driven serial input, with blocking console `read`;
- an in-kernel VFS (the host-tested `vfs` crate) with one bounded, writable
  RAM file system, reached only through `File` and `Directory` handles;
- a canonical, reproducible boot archive (`initramfs`, packed by
  `mkinitramfs`) whose programs are installed in `/bin` at boot;
- a `no_std` user runtime (with a one-shot static `Region` in place of a
  heap) and the programs `sh`, `ls`, `cat`, `write`, `edit`, `mkdir`, `rm`,
  `rmdir`, `stat`, `sync`, `wc`, `wcd`, `hello`, and `crash`. `sh` passes
  its children the console and base directory with `DUPLICATE`, so they
  can delegate; `usermode sh` in the kernel shell
  starts the user shell, and its `exit` returns;
- bounded PCI discovery, uncached MMIO and permanent DMA windows, and a
  polled VirtIO 1.x block driver bound to a disposable data disk (writes
  only to the disk whose ID is `axiom-data`);
- a FAT32 backend (`fat32`) mounted at `/disk` through a composite
  namespace with volume-tagged node ids. It writes through in a documented
  order, keeps the FAT's clean-shutdown flag, syncs at defined points, and
  mounts an unclean volume read-only (ADR 0018). `mkfatdisk` builds a
  deterministic 34 MiB test volume (or a nearly-full one), lists it with
  an independent reader, and runs the kernel's structural check on it;
- `edit`, a full-screen editor whose logic (`edit-core`) is host-tested;
  it saves through a temporary file, a rename, and a sync (ADR 0019);
- channels (ADR 0020): connected pairs of endpoint objects carrying up to
  256 bytes and 4 handles per message (copied like `spawn` grants), 4
  messages per endpoint, with `PeerClosed` when the other end is gone;
  a receiver blocks on one endpoint at a time, and endpoints themselves
  travel only at `spawn`;
- `wcd`, the first user-space service, reached only through its channel,
  with `wc` as its client;
- 230 host tests and 30 deterministic QEMU cases, three of them multi-boot,
  which also pass in an Ubuntu 24.04 container matching the CI runner.

M18 is the next milestone: what a long-lived, multi-client service needs,
before the network stack is built as one. It is **not implemented**.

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
| 0.3 | User shell and tools can edit files that survive reboot (reached) | M11–M16 |
| 0.4 | Channel IPC between user processes, a user-space network service, and a user program that resolves a name and fetches an HTTP/HTTPS resource | M17–M24 |
| Later | Limited Git fetch/clone built on the filesystem and HTTPS stack | M25 |

The primary path is user mode, then filesystem, then IPC, then networking. A
clone tool depends on all of them and is intentionally last.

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

These are hard-won facts from M0–M17. The earlier full list is under "Lessons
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
     SIGPIPE, and a `grep` that matches nothing fails too; either silently
     ends the script. Add `|| true` to such command substitutions (a
     function called as `f || …` is exempt, which hides the problem).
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
    `tools/qemu-env.sh`), so no case depends on another's writes. Only the
    boots of one multi-boot case share a disk (the `keep` kind).
  - Frames in use after boot include the block driver's 10 DMA pages and
    the windows' page tables (549 → 563). Leak baselines are taken after
    boot, as before.
- **File systems on the disk (ADR 0017):**
  - `filesystem::Namespace` is `Mounted<RamFs, Fat32<BlockDisk>>`. Node ids
    carry their volume in the top byte; backends keep it zero.
  - The lock order is `FS`, then `BLOCK`; the block layer never takes
    `FS`.
  - Keep large buffers off the stack. The ring-0 stacks are 16 KiB, and
    debug builds copy values freely: an 8 KiB cache embedded in the volume
    handle double-faulted the boot stack at mount. Put such buffers on the
    heap, allocated fallibly.
  - Index-based `readdir` rescans from the start on every call, so listings
    are quadratic in the directory's size. A looping directory turned the
    65,536-slot FAT bound into a hang; directories are capped at 4,096
    slots.
  - Test a parser against images from an independent implementation
    (`fatfs`), cross-check the two, and fuzz with a disk that panics on any
    out-of-range read. Corrupt boundary positions too: a free entry at the
    *end* of a chain went untested while the middle was covered.
  - The `block` and `shell` cases keep the writable M13 fixture;
    `fat-write` (nearly full) and `persist` get their own writable FAT
    volume; every other case shares the FAT volume, built once per run and
    attached read-only. Its hash must match across hosts.
- **Writing the disk (ADR 0018):**
  - The sync points are the `sync` syscall, the last close of a written
    description, every namespace change on `/disk`, and the kernel shell's
    `reboot`. After any `sh` command the volume is clean; it is unclean
    only while a written file is open, or after a failure.
  - Handle close cannot report a sync failure (it prints one). A program
    that must know whether its data is durable calls `sync` and checks it.
  - Open files on `/disk` cannot be unlinked, renamed, or renamed over
    (`Busy`); the RAM file system still allows it (V3, V13).
  - A failed write or flush, or `Io`/`Corrupted` after an operation's
    first change, degrades the volume until remount; the next mount is
    read-only. Mutations on a read-only volume are refused before any
    lookup, so they never report `NotEmpty` or `NotFound` instead.
  - `fatfs` is an independent reader, not an oracle: it trusts the FSInfo
    free count it wrote (4 clusters off on the fixture), puts long-name
    entries before `.` and `..`, and names the root cluster (not 0) in
    `..` of the root's children. Find entries by name, count free space
    with `fat32`, and accept both `..` forms.
  - Injected write failures come from `block::fail_writes` (test kernels
    with `test-fat-write`); reads keep working, so the failure lands on a
    write deterministically. A real device timeout also fails reads, and
    whether an operation then changed anything depends on the cache.
  - End-state checks miss rarely taken paths: the structural check after
    random operations did not catch truncation to zero leaking its chain,
    or long-name entries surviving a delete. Test each path directly.
- **The firmware writes FAT volumes.** Without a UEFI variable store, OVMF
  keeps its variables in an `NvVars` file on the first writable FAT volume
  it finds: the data disk, once it was writable. Every boot gets a fresh
  copy of the variable-store template (`prepare_firmware_vars`, found
  beside the code image or set with `OVMF_VARS`). Read-only attachment had
  hidden this since M14.
- **Multi-boot cases (`tools/test-serial.sh`):**
  - `case_boots` gives a case's boot count; boot N > 1 is the session
    `CASE-N`, with its own log and `check_case` branch, on the same disk.
  - Interactive boots run the `disk` image (the kernel shell); kernel-test
    boots run the case's own image.
  - Between boots, `host_check` (structure, clean or unclean) and
    `host_lists` (exact names and sizes) inspect the disk on the host.
  - `drive_session` sends whole lines ending in `\r`, except `r:TEXT>>KEYS`
    (raw keys, then wait for TEXT to appear once more than before) and
    `q:KEYS` (raw keys that end a program run from `sh`). Full-screen
    programs repeat their status line, so check their messages with
    `expect_seen`, not exact counts, and anchor lines that follow them
    without `^` (escape sequences precede them on the same line).
- **Testing a user program from kernel code (M16):**
  `loader::start_program` runs a `/bin` program exactly as the kernel
  shell does. Feed it input with `console::inject_input` in chunks, only
  while the ring is empty (it holds 255 bytes and drops the rest), poll
  `process::try_wait` around `scheduler::kernel_yield`, and require that
  the program consumed every byte. Print a newline after it exits: its
  last output may not end one.
- **Programs that need memory:** claim a static `user_runtime::Region`
  once (it lands in `.bss`: pages, not file bytes). Keep the 16 KiB stack
  for small buffers. Count pages from the ELF program headers against the
  48-page limit.
- **Show results before handling typed-ahead keys.** A program that draws
  once per console read can lose a message under keys that arrive in the
  same read; the editor draws right after any key that leaves one.
- **Testing blocking syscalls (M17):** the syscall proxy's `post` starts a
  call without waiting and `finish` collects it, so a test can leave a
  proxy blocked (check `scheduler::state(slot)`, with a deadline) and act
  from another proxy or from the kernel: `ipc::kernel_pair` gives two
  proxies the two ends of a channel, and `process::close_in` kills a
  proxy's child. `finish` waits without a deadline, so a lost wakeup hangs
  the case until the harness's 60 s timeout; mutation checks of wake paths
  end that way.
- **Exhausting the object arena in a test:** insert placeholder objects
  (`Object::Heap`) through `objects::with_objects` until one slot is left,
  run the operation, then release them.
- **A new object kind** touches `Object`, `Object::kind`, `finalize` (what
  it releases, within the release batch), `tests::counts`, and the shell's
  `objects` line (which already lists every kind).
- **Checks repeated for safety hide each other from mutation tests:**
  `receive` checks `READ` before validating memory and again under the
  lock, so only removing both is observable. Record such pairs.
- **The nearly-full image already has a `filler.bin`** (the file that makes
  it nearly full). Creating that name with truncation frees the volume;
  tests use other names.
- **Editing files by script:** assert that every replacement matched.
  rustfmt reflows code, and a silent non-match once left a change
  unapplied while the build stayed green.
- **Run the Linux container check before calling a milestone done.** QEMU
  8.2 (CI) and 11.1 (macOS) schedule differently. The M10 console-input bug
  only showed in the container. The container copies the source without
  `target/` and needs several GB of free disk; M10's first attempt filled
  the Mac's disk. Compare `sha256sum target/initramfs.img` with the macOS
  build: the archive must be identical across hosts. The container needs
  `git` and the repository's `.git` (the layout check uses `git ls-files`).
  Never copy a tree *with* `target/` for a side run: `cp` gives the copied
  artifacts new timestamps, cargo trusts them over the sources, and the
  build uses stale crates.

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
| M14 | Read-only FAT32 on a separate data disk | Complete (`9102f07`) |
| M15 | Writable FAT32 with persistence and recovery rules | Complete (`3e09cae`) |
| M16 | User-space text editor | Complete (`875ac3a`) |
| M17 | Channel IPC with handle transfer, proven by a user-space service | Complete (`7add3af`) |
| M18 | Waiting on several channels, endpoint transfer, and a multi-client service | Not started |
| M19 | VirtIO network device, bounded packet buffers, and frames for a user-space service | Not started |
| M20 | Network service: Ethernet, ARP, IPv4, and ICMP (`ping`) | Not started |
| M21 | Network service: UDP, DHCP, and DNS | Not started |
| M22 | Network service: TCP client | Not started |
| M23 | HTTP client and curl-like user program | Not started |
| M24 | TLS, certificate validation, and HTTPS | Not started |
| M25 | Limited Git smart-HTTP clone | Not started |

---

## Completed since 0.1.0

The original instructions are in Git history: M7 and M8 in
`git show 05bd6e2:docs/BUILD_SPEC.md`, M9 in
`git show 41cdb2f:docs/BUILD_SPEC.md`, M10 and M11 in
`git show bd1b31a:docs/BUILD_SPEC.md`, M12 in
`git show 4518a7c:docs/BUILD_SPEC.md`, M13 in
`git show 68bdf96:docs/BUILD_SPEC.md`, M14 in
`git show 61a2c7b:docs/BUILD_SPEC.md`, M15 in
`git show 8902fbc:docs/BUILD_SPEC.md`, M16 in
`git show b060cc3:docs/BUILD_SPEC.md`, M17 in
`git show 6c99006:docs/BUILD_SPEC.md`, and M0–M6 in
`docs/archive/BUILD_SPEC-0.1.0.md`.

| Milestone | Result | Record |
|---|---|---|
| M7 — ring 3 and syscalls | Upper-half kernel layout; user window in level-4 entry 1; ring-3 GDT segments and a guarded `RSP0` stack; `int 0x80` trap gate (`write`, `exit`); validated handles and pointers; every CPL-3 exception contained; per-context handle table fed by `delegate_to`; QEMU cases `user` and `user-negative` | ADR 0009, invariants U1–U9, I8 |
| M8 — static ELF program | `user-hello` (static `ET_EXEC` at `0x80_1000_0000`) shipped as the ramdisk; `elf-check` validator (24 host tests); validate-then-map loader with R/RX/RW page kinds and zeroed BSS; `usermode` runs the ELF; QEMU cases `elf` and `elf-malformed` | ADR 0010, invariants U10–U12 |
| M9 — processes and address spaces | Checked frame free list and frames-in-use accounting; per-process level-4 tables sharing a frozen kernel half; `object-arena` (reference-counted, generation-checked `ObjectId`s); `spawn`/`wait`/`close` with the kernel as parent (grants passed as entry arguments); pool of 8 guarded ring-0 stacks; `close`/`duplicate`/`yield` syscalls; QEMU cases `process` (50 leak-free cycles) and `handles` | ADR 0011, invariants F2/F4/F6, P6/P7, O1–O5 |
| M10 — preemptive scheduling | Per-thread kernel contexts on each ring-0 stack; the boot context as the kernel thread; ring-3-only preemption; deferred reaping; kill; `process::start` and non-blocking `try_wait` (the shell's `usermode` no longer blocks); COM1 receive interrupt into a 256-byte ring; `read` (6) and `sleep` (7) block, `yield` (5) yields; x87/SSE disabled for ring 3; QEMU cases `sched` and `input` | ADR 0012, invariants S1–S7, C1, I1 |
| M11 — VFS and RAM file system | `vfs` crate (`FileSystem` node protocol, path normalization, namespace functions, `OpenFile`, bounded `RamFs`; 22 host tests); `File` and `Directory` kinds; error codes 7–14; syscalls 8–16, with `read`/`write` on files; a root directory boot handle; heap 256 KiB → 2 MiB; the syscall proxy; QEMU cases `fs` and `fs-negative` (67 checks). Also fixed M10's console-input ownership (found in the Linux container) | ADR 0013 (ADR 0012 amended), invariants V1–V6 |
| M17 — channel IPC and a first service | Channel endpoints as arena objects linked by generation-checked ids; `channel` (20), `send` (21, never blocks, `Busy` when full), `receive` (22, blocks; `PeerClosed`, error 18); 256-byte, 4-handle messages, 4 per endpoint, queues allocated at creation (`kernel/message-queue`, host-tested); handle transfer with `spawn`'s rules, all-or-nothing receive, queued handles released with their endpoint; endpoints not sendable (no cycles); `Block::Message` with per-slot wake flags; `wcd` service and `wc` client; `sh` grants `DUPLICATE`; QEMU cases `ipc` (49 checks) and `service` | ADR 0020, invariants X1–X4 |
| M16 — user-space text editor | `edit` (`user-edit`) with host-tested `edit-core` (text buffer, escape-sequence decoder, ANSI frames on a fixed 80x24 terminal, editing state machine, load/save through a `Storage` trait; 29 host tests); a static 64 KiB buffer through `user_runtime::Region`; saves via an exclusive temporary file, a rename, and a sync, leaving the file unchanged on failure, with distinct `NoSpace`/`Io`/`Unsupported` messages; a two-step quit for unsaved changes; raw-key harness steps; QEMU cases `edit` (29 checks, kernel-injected keys, full-disk, failing-device, and read-only saves) and `editor` (two interactive boots) | ADR 0019, invariant R6 |
| M15 — writable FAT32 and persistence | `fat32` writes in a documented order (overwrite, extend, create with long names and aliases, truncate, delete, `mkdir`/`rmdir`, rename with replace and directory moves), mirrored FATs, FSInfo marked unknown, an exact free count, and a structural `check`; the FAT clean flag, read-only mounts of unclean volumes, and degraded volumes after failures; `Busy` for open nodes; `sync` (19), with syncs on the last close of a written file, namespace changes, and `reboot`; programs `rm`, `rmdir`, `sync`; `mkfatdisk --nearly-full` and `--check`; multi-boot harness cases with host checks between boots, and a per-boot UEFI variable store; QEMU cases `fat-write` (63 checks plus an unclean read-only boot) and `persist` (the acceptance) | ADR 0018, invariants V12–V15 |
| M14 — read-only FAT32 | `fat32` crate (validated boot sector, classified FAT entries, whole-chain checks, 4,096-slot directories, long names and NT case flags, a heap sector cache; 13 host tests on `fatfs` images, including 600 fuzz rounds); `vfs::Mounted` with volume-tagged 64-bit node ids; `/disk` mounted read-only at boot; errors `Io` (16) and `Corrupted` (17); `mkfatdisk` (deterministic volume, `--list` for host inspection); QEMU cases `fat` (44 checks) and `disk` (interactive acceptance) | ADR 0017, invariants V7–V11 |
| M13 — PCI, DMA, VirtIO block | `pci` crate (bounded enumeration, BARs, capabilities; 7 host tests) with configuration mechanism #1 under `arch`; uncached MMIO window refusing RAM; permanent DMA window; `virtio-blk` crate (modern transport, split queue, validated completions, reset on timeout or malformed completion; 12 host tests against a simulated device); `kernel/src/devices` (boot scan, binding, polled `read`/`write`/`flush`, `axiom-data` write gate); `mkdatadisk` fixture disk attached fresh per run; shell `devices` and `sector`; QEMU case `block` (46 checks) | ADR 0016, invariants D1–D5 |
| M12 — userland and user shell | Canonical `initramfs` archive and `mkinitramfs` packer (11 host tests), installed in `/bin` at boot; user `spawn` (17) and `wait` (18) from a `File` handle, `InvalidImage` (15); entry arguments in `r8`/`r9`; `user-runtime` and programs `sh`, `ls`, `cat`, `write`, `mkdir`, `stat`, `hello`, `crash`; `shell-core` quit, fallback, and one line per poll; `usermode <program> [args]` with a foreground child owning input; QEMU cases `spawn` (45 checks) and `userland` (interactive acceptance) | ADR 0014, ADR 0015, invariants R1–R5 |

What M18 inherits, which its plan below accounts for:
- **A receiver waits on one endpoint.** `receive` registers the thread's
  slot in that endpoint's waiter mask and blocks on `Block::Message`; any
  send to it, or its peer's destruction, sets the slot's wake flag (X3).
  Waiting on several endpoints can reuse the flag: register on each, wake
  on any, and deregister (or tolerate stale bits, which only cause
  spurious wakes that a re-check absorbs).
- **Endpoints cannot be sent** (`WrongKind`): an endpoint queued in its own
  peer, or in a longer cycle of queues, would keep itself alive. Allowing
  transfer needs a rule that makes such cycles impossible or harmless,
  with a proof and tests.
- **Bounds:** a destroyed endpoint releases at most 16 queued handles into
  a release batch of 18 (checked at compile time). Endpoints in queues add
  to what a destruction can release, and an endpoint released from a queue
  may itself hold queued handles: a release chain, not just a batch.
  64 objects in the arena, 16 handles per process.
- **Services today live as long as one client.** `wcd` serves the one
  channel it was started with and exits on `PeerClosed`. There is no way
  for an unrelated program to reach a running service: grants are the only
  path, and `usermode` and `sh` pass exactly two (console and directory)
  of the four `spawn` allows.
- **`send` never blocks** (`Busy` when the peer's queue is full), so a
  service answering many clients must handle a slow client without
  stalling the others.
- **ABI numbering (rule 9):** the next syscall is 23 and the next error
  code 19.
- **Tests:** the proxy's `post`/`finish`, `ipc::kernel_pair`, and
  `process::close_in` (see the engineering notes); `wc`/`wcd` and the
  `ipc` case are the models.

---

## M18 — waiting on several channels, endpoint transfer, and a multi-client service

### Prerequisite

M17's `ipc` and `service` cases pass on macOS and in the Linux container.

### Scope

- **Waiting on several sources:** one call that blocks until any of a
  bounded set of channel endpoints has a message or has lost its peer, and
  says which. Design it so the frame handle of M19's network driver can
  join the set later. Bound the set and the work per wake; keep the
  no-lost-wakeup rule (X3) and the scheduler's independence from `OBJECTS`.
- **Endpoint transfer:** allow channel endpoints in messages with a rule
  that keeps reference cycles from leaking. For example: refuse sending an
  endpoint through its own channel, and release an endpoint's queued
  endpoints when it loses its last *handle*, not only its last reference;
  or another rule recorded with its proof. Release chains (endpoints
  inside endpoints) must stay bounded or iterative.
- **Reaching a long-lived service:** choose how an unrelated program gets a
  first channel to a running service without a general naming service: for
  example, a well-known grant slot that `usermode` and `sh` pass on,
  holding a "connect" endpoint to which a client sends a fresh endpoint of
  its own. Record the convention (ADR 0015's slots, rule 9 if the ABI
  changes).
- **Prove it with a multi-client service:** turn `wcd` (or a new service)
  into a long-lived one that serves several clients at once on their own
  channels, keeps serving when one client dies or stalls (its replies
  fail with `Busy` or `PeerClosed`), and releases everything a client
  left.
- Record the ABI and invariants (extend X1–X4) in an ADR.

### Acceptance

- Two or more clients use one running service concurrently through their
  own channels; killing one, or one that stops reading, does not stall
  the others.
- A program started from `sh` reaches the service through the chosen
  convention, without being its parent.
- Endpoints sent in messages work, rights never grow, and the cycles the
  rule addresses are tested: their objects are destroyed when no handle
  can reach them (counts back at baseline).
- The multi-wait call is refused with defined errors for bad handles,
  wrong kinds, missing rights, and over-large sets, before it blocks.

### Stop before

Shared memory or submission/completion rings, a general naming or
discovery service, device grants for user-space drivers, moving the VFS or
drivers out of the kernel, or networking.

---

## M19 — VirtIO network device and packet buffers

### Prerequisite

M18's multi-source waits and endpoint transfer are complete. Decided after
M17: the network driver stays kernel-resident, like the block driver, and
the protocol stack from Ethernet up runs as a user-space network service
(see "Network driver in the kernel, stack as a service"). Reconfirm the
networking roadmap before starting.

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
- **Hand frames to user space.** The driver serves raw frames to exactly
  one privileged client, the network service, through a handle it can wait
  on beside its client channels (M18): for example, a kernel-owned channel
  endpoint carrying frames, or a device object with its own send and
  receive. Decide in this milestone's ADR, with the copy cost per frame
  (no shared memory yet), who may hold the handle, and how the service is
  started (by the kernel at boot, or by `usermode`).
- Add bounded RX/TX buffer pools with explicit device/kernel ownership.
- Validate descriptor lengths and device-written metadata before use.
- Add deterministic QEMU network configuration isolated from the public
  Internet for tests. Record the topology for M19–M24 in an ADR, covering the
  peer for raw frames, the ICMP target, the DHCP server, a controlled DNS
  server, and the HTTP/TLS test servers. The candidates are QEMU user
  networking with `guestfwd`/`hostfwd` to repository-owned host-side test
  servers, or a socket netdev to a second QEMU peer. Every piece must run
  identically on macOS and Linux CI without root.

### Acceptance

- A user-space program holding the frame handle transmits and receives
  known Ethernet frames against a controlled test peer.
- Buffer exhaustion drops or backpressures according to a documented policy.
- Malformed completions and oversized frames are rejected without memory
  corruption.

### Stop before

IP, sockets, DHCP, DNS, TCP, TLS, bridging, real NIC drivers, or a
user-space driver (it needs MMIO, DMA, and interrupt grants first).

---

## M20 — Ethernet, ARP, IPv4, and ICMP

### Prerequisite

M19 reliably exchanges raw frames.

### Scope

- From here through TCP (M22), every protocol layer runs in the user-space
  network service (`system/networking/`), built as host-tested `no_std`
  libraries plus the service program. The service holds the frame handle
  (M19) and serves clients over channels, each client on its own channel
  (endpoint transfer, M18).
- Ethernet II framing and ethertype dispatch.
- ARP cache with bounded entries, expiry, request coalescing, and validation.
- IPv4 parsing/serialization with checksum validation, length checks, TTL, and
  a deliberately limited fragmentation policy (initially reject fragments).
- ICMP echo request/reply and a user-space `ping` tool, a client of the
  network service, which it reaches through the convention M18 chose for
  long-lived services.
- Define the service's protocol (versioned messages, limits, failure
  semantics: peer death, cancellation, backpressure) in an ADR; later
  milestones extend it.
- Static address configuration for deterministic tests.

### Acceptance

`ping` reaches a controlled QEMU peer; ARP resolution is observed; malformed
frames, bad checksums, fragments, and oversized lengths are safely rejected.

### Stop before

IPv6, routing, UDP, DHCP, DNS, TCP, firewalling, or raw-socket exposure.

---

## M21 — UDP, DHCP, and DNS

### Prerequisite

M20 IPv4 and ICMP tests pass.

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
M19 topology ADR, which also has to produce the malformed responses.

### Stop before

IPv6, multicast APIs, TCP, general socket compatibility, mDNS, or DNSSEC.

---

## M22 — TCP client

### Prerequisite

M21 provides stable IP configuration and DNS.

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

## M23 — HTTP client and curl-like program

### Prerequisite

M22 TCP client tests pass.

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

## M24 — TLS and HTTPS

### Prerequisite

M23 HTTP is stable and filesystem-backed configuration is available.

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

## M25 — limited Git smart-HTTP clone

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

The data disk's FAT32 volume ignores case in lookups, limits names to 64
bytes, refuses some characters, caps directories at 4,096 slots, and has
no timestamps or permissions (ADR 0017, ADR 0018). Reject repositories
whose tree cannot be represented, such as paths that differ only in case,
rather than checking out a lossy copy.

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

### Network driver in the kernel, stack as a service (decided after M17)

The VirtIO drivers (M13, M19) stay in-kernel prototype scaffolding: a
user-space driver needs MMIO, DMA, and interrupt grants (ARCHITECTURE §11),
and without an IOMMU even those give weaker guarantees. The network stack is
different: it is parsing and state machines, with no device access beyond
frames. So, decided after M17, it runs from the start as a user-space
network service (M20–M22) that holds the driver's frame handle and serves
programs over channels.

M17 showed what that needs first, which M18 adds: a service must wait on
several sources at once (its clients and the device), and each client must
get its own channel (endpoint transfer, without reference cycles).

Protocol parsing above TCP stays in user programs and libraries: the HTTP
client (M23), TLS and certificate validation (M24), and the Git client
(M25). The kernel's exposure ends at raw frames.

### IPC before networking (decided after M16)

Until M16, no milestone introduced channel IPC, and as written, 0.4 would
have ended with the VFS, FAT32, block and network drivers, and TCP all in
the kernel. The post-M16 revision put channel IPC first (M17), proven by a
user-space service, so the largest kernel-resident subsystem (networking)
can be planned against a real service boundary. M17 delivered channels
and a first service (`wcd`); the post-M17 revision then placed the network
stack in a user-space service, after one more IPC milestone (M18). Moving
the VFS, FAT32, or the block driver behind channels is not yet scheduled;
each needs its own milestone.

### FAT32 is a bootstrap format

FAT32 is chosen for host interoperability and inspectable test images, not as
the final Axiom filesystem. Its weak crash behavior is documented in ADR
0018: an interrupted update is detected through the clean flag and the
volume is mounted read-only, never repaired. A
future native filesystem decision requires a separate design and ADR.

### Scope guardrail

The table is a horizon, not a commitment to implement M7–M25 unchanged. After
every accepted milestone, rewrite the remaining plan around the evidence. In
particular, split any milestone whose implementation cannot remain reviewable
and independently testable.
