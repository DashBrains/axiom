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

Axiom 0.1.0 is released (M0–M6). Since then, M7 and M8 are complete. The
current system provides:

- x86_64 UEFI boot under QEMU q35, with every kernel mapping in the upper
  half and a 1 GiB user window in the lower half;
- serial diagnostics and an interactive kernel shell;
- exception and panic reporting; every exception taken in ring 3 is contained;
- physical-frame allocation (allocate-only), kernel paging that only adds
  mappings, user-window mapping with W^X, and a fixed 256 KiB heap;
- a 100 Hz PIT timer and cooperative kernel-task executor;
- typed handles with generation, kind, and rights checks, plus cross-table
  delegation;
- ring 3 behind an `int 0x80` syscall gate (`write`, `exit`), with validated
  handles and pointers;
- a workspace-built static ELF (`user-hello`) delivered as the ramdisk,
  validated by the host-tested `elf-check`, and loaded W^X;
- 80 host tests and 13 deterministic QEMU cases.

M9 is the next milestone. It is **not implemented**.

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
- `cargo fmt --all --check` and `cargo metadata`;
- `cargo clippy --workspace --all-targets -- -D warnings`, repeated for every
  `qemu-test`/`test-*` kernel feature (discovered from
  `crates/kernel/Cargo.toml`);
- `cargo test --workspace --exclude kernel`;
- `tools/build-image.sh --release`, which builds `user-hello` first and ships it
  as the ramdisk;
- `tools/test-serial.sh`.

Also run `tools/test-serial.sh --release`, and repeat `tools/ci.sh all` in an
Ubuntu 24.04 container with the CI runner's packages (`qemu-system-x86`,
`ovmf`) before pushing. QEMU versions differ in exception behavior: the M7
non-canonical-stack check reports #GP under QEMU 11.1 and #PF under QEMU 8.2.

In addition, boot the normal image with `tools/run-qemu.sh` and drive the shell
through stdin, ending with `reboot`. This is an interactive smoke test, not a
deterministic check. On macOS, also run `tools/ci.sh` locally, because CI only
covers Linux and the scripts must keep working under bash 3.2.

Extend `tools/test-serial.sh`, the README test table, and CI when a milestone
adds a QEMU case. Tests require deterministic timeouts and defined guest exit
paths.

## Engineering notes carried forward

These are hard-won facts from M0–M8. The earlier full list is under "Lessons
carried forward" in `docs/archive/BUILD_SPEC-0.1.0.md`.

- **Adding a QEMU case:**
  1. Add a `test-<name> = ["qemu-test"]` kernel feature and count it in the
     at-most-one check in `qemu_tests.rs`.
  2. Success ends in `ExitCode::Success` (status 33). Expected fatal behavior
     ends in the panic path (35). `reboot` exits with 0 under `-no-reboot`.
  3. Add the case to `tools/test-serial.sh` with exact line patterns, and to
     the README table. Interactive steps go in `shell_steps`.
  4. Assert on counts and exact lines, never on wall-clock time. QEMU's TCG
     clock is emulated, and every image runs with the timer on.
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
  `ring3::programs` (test kernels only). Real programs are ELF images. One
  user context exists at a time: create the next only after the previous one
  is dropped, or mapping the same window pages fails.
- **User program builds:** a user binary is a workspace crate with
  `forced-target = "x86_64-unknown-none"`. Its own `build.rs` passes
  `-T link.ld --no-pie --strip-debug` with `rustc-link-arg-bins`, so only that
  binary becomes an `ET_EXEC` and the kernel stays a static PIE (ADR 0010).
- **Lint the whole workspace:** per-crate clippy runs missed a lint in
  `user-hello` that `tools/ci.sh` caught. Always finish with `tools/ci.sh
  all`.

## Current roadmap

| Milestone | Outcome | State |
|---|---|---|
| M7 | Ring 3, contained faults, and validated `int 0x80` syscalls | Complete (`4122abf`) |
| M8 | Workspace-built static ELF `hello` loaded from ramdisk | Complete (`e92a6ef`) |
| M9 | First-class process/address-space objects and per-process resources | Not started |
| M10 | Preemptive user scheduling and blocking waits | Not started |
| M11 | VFS and writable RAM filesystem with file-handle syscalls | Not started |
| M12 | Initramfs userland, program lookup, and user-space shell/tools | Not started |
| M13 | PCI discovery, DMA primitives, and VirtIO block device | Not started |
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
`git show 05bd6e2:docs/BUILD_SPEC.md`, and M0–M6 in
`docs/archive/BUILD_SPEC-0.1.0.md`.

| Milestone | Result | Record |
|---|---|---|
| M7 — ring 3 and syscalls | Upper-half kernel layout; user window in level-4 entry 1; ring-3 GDT segments and a guarded `RSP0` stack; `int 0x80` trap gate (`write`, `exit`); validated handles and pointers; every CPL-3 exception contained; per-context handle table fed by `delegate_to`; QEMU cases `user` and `user-negative` | ADR 0009, invariants U1–U9, I8 |
| M8 — static ELF program | `user-hello` (static `ET_EXEC` at `0x80_1000_0000`) shipped as the ramdisk; `elf-check` validator (24 host tests); validate-then-map loader with R/RX/RW page kinds and zeroed BSS; `usermode` runs the ELF; QEMU cases `elf` and `elf-malformed` | ADR 0010, invariants U10–U12 |

What M9 and M10 inherit, which the plans below account for:
- **One address space:** the user window lives in the kernel's own page
  tables. User pages are unmapped at teardown, but their frames are dropped,
  not freed (F2).
- **One context at a time:** the entry and exit machinery in `ring3` holds
  single global state: the saved kernel stack pointer, an `ACTIVE` flag, the
  exit result, and `usermode::CURRENT`. The ring-0 entry stack (`RSP0`) is
  shared.
- **Run to completion:** `UserContext::run_at` returns only when the program
  exits or faults. Nothing preempts it.
- **Frame accounting:** `memory::stats().allocated_frames` counts frames ever
  handed out, and only grows. It is not a count of frames in use.
- **Handle tables:** `HandleTable<KernelObject, N>` stores a fixed enum of
  boot objects. There is no object arena or liveness tracking yet.

---

## M9 — process and address-space objects

### Prerequisite

M8 loads, runs, and contains one ELF program reliably, and the M7 and M8 QEMU
cases pass.

### Scope

Turn the single M7 context into explicit kernel-owned resources:

- `Process` object: lifecycle, exit state, parent-independent identity, and
  process-owned handle table;
- `AddressSpace` object: page-table root, user mappings, and ownership record;
- `Thread` object: saved general registers, instruction/stack pointers,
  kernel stack, and runnable/blocked/exited state;
- a small object arena using copyable `ObjectId` values in handle tables;
- reference/liveness rules so closing the last handle cannot leave a dangling
  object reference;
- frame and page-table reclamation sufficient to run and destroy programs
  repeatedly without monotonically exhausting memory;
- structured `spawn`, `wait`, `yield`, `close`, and `duplicate` ABI operations.

**Frame reclamation breaks an M3 invariant.** The M3 frame allocator is
allocate-only, and invariant F2 says handed-out frames are never freed. M9
must:
- add a free path (for example a free list or bitmap) that accepts only
  `Frame` tokens;
- rewrite the F-series invariants, including the rule that a freed frame is
  unmapped everywhere before reuse;
- record the allocator change in an ADR.

**Per-process page tables.** An `AddressSpace` gets its own level-4 table.
- **Kernel half:** it shares the kernel's upper-half entries (256–511) by
  copying them when the table is created.
- **Future kernel entries:** a kernel mapping later created in a new upper
  level-4 entry would be missing from existing address spaces. So either
  pre-create every kernel-half level-4 entry at boot, or confine new kernel
  mappings to entries that already exist. Record the rule as an invariant.
- **Switching:** entering and leaving a program switches CR3. A single CPU
  needs no TLB shootdown, but unmapping must still invalidate the pages it
  removes.

**Frame accounting.** Add a frames-in-use statistic, distinct from the
ever-allocated count. The leak checks below compare frames in use.

**Unmapping returns frames.** `unmap_user_page` currently drops the frame.
With reclamation, unmapping and address-space destruction must return every
user frame and every user-half page-table frame, after the TLB invalidation
and never while any mapping still refers to them.

**Syscalls.** `close` and `duplicate` become syscalls tested from ring 3 with
the embedded probe program in test kernels. `spawn` and `wait` are kernel
APIs with the kernel as parent (see the spawn source below). Freeze the new
numbers and argument conventions in an ABI ADR (rule 9).

**Spawn source.** Until M12 introduces a multi-program initramfs, the only
program is the ramdisk's `user-hello`. The kernel acts as the parent for
spawn, wait, and rights checks, spawning the ramdisk image. A user-space
parent that spawns another program waits for M12, unless M9 deliberately adds
a minimal multi-image ramdisk format (record the choice in the ADR).

Do not expose global kernel handles. Child processes receive only explicitly
duplicated handles with equal or reduced rights.

### Acceptance

- Run and destroy `user-hello` repeatedly (for example 50 times) without
  increasing live process, thread, handle, mapping, or frames-in-use counts
  after each cycle. Also run a program that faults, and one rejected by the
  loader, in the same loop.
- Kernel-half mappings are identical in every address space, and user pages
  of one address space are absent from the kernel's own table.
- A stale process/thread handle fails after object destruction.
- Handle rights cannot escalate across spawn or duplicate.
- A parent (the kernel, per the spawn source above) can wait for and retrieve
  an exit status.

### Stop before

Concurrent user execution, preemption, `fork`, shared writable address spaces,
signals, IPC services, or POSIX process semantics.

---

## M10 — preemptive user scheduling and blocking waits

### Prerequisite

M9 can create and destroy independent process/thread objects without leaks.

### Scope

- Extend the scheduler from borrowed kernel tasks to owned schedulable thread
  contexts.
- **Replace M7's single-context machinery.** Each thread gets its own kernel
  stack, installed in `TSS.RSP0` on every switch, and its own saved user
  register state. The global resume stack pointer, `ACTIVE` flag, and
  `CURRENT` pointer go away.
- **Timer entry from ring 3:** the timer handler is currently an
  `x86-interrupt` function that cannot switch threads. From CPL 3, it needs
  either a naked entry that saves the full register state, or a
  "reschedule on return to user" flag checked on a common return path.
- Preempt user threads on the timer tick. Keep interrupt work minimal, and
  choose the next thread after returning to controlled scheduler code.
- **Preemption rule:** preempt only when the interrupted context is at CPL 3.
  Kernel code is never preempted, and a thread never blocks or switches while
  holding a spin lock. On one CPU, this keeps every existing spin lock
  deadlock-free. Record it as an invariant.
- **Console input without polling:** a blocking wait on console input needs
  the COM1 receive interrupt, with its handler moving bytes into a bounded
  ring buffer and waking the reader. That changes invariants C1 ("no IRQ reads
  the UART") and I1, and needs an ADR.
- Add runnable, blocked, and exited queues with fixed or explicitly bounded
  capacity.
- Add blocking waits for console input, child exit, and timers.
- Preserve the existing cooperative kernel-task path or migrate it behind a
  common scheduler interface without rewriting shell logic unnecessarily.
- **SIMD/FPU policy:** decide it and record it in the ADR. `user-hello` is
  soft-float, but nothing stops a user program from executing SSE, and the
  kernel saves no SIMD state. Either disable SIMD for ring 3 (so the
  resulting #UD or #NM is contained) or save and restore it per thread.
- **Blocking console reads:** add a `read` syscall, with the same validation
  rules as `write`, so a user program can block on console input.

### Acceptance

- A non-yielding user loop cannot freeze the kernel or another user program.
- Two user programs make measurable progress under timer preemption.
- A blocked reader consumes no polling rounds until input arrives.
- Exit and fault cleanup still releases resources.

### Stop before

SMP, real-time classes, priorities, signals, `fork`, or arbitrary shared memory.

---

## M11 — VFS and writable RAM filesystem

### Prerequisite

M10 provides preemptible user threads and blocking waits.

### Scope

- Define protocol-shaped VFS interfaces for lookup, open, read, write, seek,
  close, create, truncate, unlink, mkdir, rmdir, rename, stat, and readdir.
  M15 deletes files, and M16's safe save depends on rename, so both belong in
  the interface from the start. A backend may return an explicit "unsupported"
  error for operations it has not implemented yet.
- Implement one in-kernel RAM filesystem as prototype scaffolding. Keep its
  interface independent enough to move behind IPC later.
- Add `File`, `Directory`, and any required rights to the ABI/object model.
- Expose file operations only through process-owned handles.
- Normalize and validate paths; reject embedded NUL, invalid UTF-8 policy
  violations, excessive length/depth, `..` escape, integer overflow, and
  directory/file type mismatches.
- Define open-file-description semantics: offset ownership, append behavior,
  close, duplicate, and what is shared between duplicates.
- Expand or make the heap grow deliberately before using unbounded-looking
  filesystem data structures. Every structure retains an enforced limit.

### Acceptance

- QEMU creates directories and files, writes across internal buffer/page
  boundaries, seeks, reads identical bytes, truncates, lists, and closes.
- Rights tests reject writing a read-only handle and directory/file misuse.
- Path and capacity exhaustion return errors without corrupting the tree.
- Closing the last reference reclaims the open-file description.

### Stop before

Persistent storage, mounts, symlinks, permissions by user identity, mmap,
filesystem services, or POSIX completeness.

---

## M12 — initramfs userland and user-space shell

### Prerequisite

M11 file syscalls and RAM filesystem tests pass.

### Scope

- Package multiple validated ELF programs in a deterministic initramfs. It
  replaces M8's single-ELF ramdisk, uses the same `boot-image --ramdisk`
  delivery, and needs a documented archive format (ADR). Every contained
  program still passes `elf-check`, and the archive parser is host-tested
  like `elf-check`.
- Add program lookup and spawn-by-path without embedding each application in
  kernel code. The kernel shell's `usermode` command becomes a spawn by
  name.
- Each user program is a workspace crate built like `user-hello` (its own
  `build.rs` link arguments and linker script). Factor the shared runtime
  (`_start`, syscall wrappers, panic handler) into a `no_std` user-runtime
  crate instead of copying it.
- Add user ABI/runtime wrappers for process, console, and file operations.
- Port `shell-core` into a user-space `sh` program.
- Add small user programs: `hello`, `ls`, `cat`, `write`, `mkdir`, and `stat`.
- The kernel shell remains available as a recovery/debug console until the
  user shell is proven reliable.

### Acceptance

```text
axiom$ mkdir /notes
axiom$ write /notes/hello.txt hello
axiom$ cat /notes/hello.txt
hello
axiom$ ls /notes
hello.txt
```

The shell launches distinct ELF programs, unknown programs return an error,
and one crashed application does not terminate the shell or kernel.

### Stop before

Pipelines, redirection syntax, environment variables, dynamic linking,
persistent files, or replacing the recovery shell.

---

## M13 — PCI, DMA, and VirtIO block device

### Prerequisite

M12 boots to a reliable user-space shell and existing tests remain green.

### Scope

- Add bounded PCI discovery for the QEMU q35 configuration.
- **MMIO mappings:** today's paging layer maps only owned RAM `Frame`s
  (invariants F4 and P3). Add a separate, uncached MMIO mapping API for BARs,
  with its own invariants: device memory never comes from the frame
  allocator, and is never handed to it. Do not expose the physical-memory
  alias to drivers or user code.
- Add DMA-buffer ownership primitives returning both kernel virtual and device
  physical addresses. Buffers are pinned for the request lifetime.
- **Transport:** implement one VirtIO block transport/device variant that both
  pinned QEMU versions support (11.1 on macOS, 8.2 in CI), and record the
  choice in an ADR.
  - Legacy/transitional VirtIO with an I/O-port BAR needs no MMIO mapping.
  - Modern VirtIO needs MMIO, so weigh the two.
- **Completion:** use bounded polling. The PIC-only interrupt design
  (ADR 0005) cannot deliver MSI, and PCI INTx routing through the legacy PIC
  is not worth building. Device interrupts wait for a dedicated APIC/IOAPIC
  step, which must be planned explicitly if a later milestone needs it.
- Implement descriptor/available/used queues, read, write, flush, timeout,
  and device-error paths.
- Add a separate disposable data-disk image to runners and CI.

### Acceptance

- Read known sectors, write a noncritical sector, flush, reread, and compare.
- Reject out-of-range sectors and malformed device responses.
- A timeout or device error does not deadlock the kernel.
- The UEFI boot disk is never selected as the writable test disk.

### Stop before

Partitions, filesystems, general driver framework, hotplug, multiple devices,
IOMMU isolation, or real hardware support.

---

## M14 — read-only FAT32 data filesystem

### Prerequisite

M13 reliably reads the separate data disk.

### Scope

- Parse MBR/GPT only as needed for the controlled test image, or use a
  documented whole-disk FAT32 volume; choose in an ADR.
- Validate FAT32 boot sector, geometry, FAT chains, directory entries, sizes,
  cluster arithmetic, loops, and all disk bounds.
- Mount the volume read-only through the M11 VFS.
- Support root/subdirectories, short names, regular-file reads, seek, stat,
  and readdir. Long-file-name support may be deferred if explicitly rejected.
- **Name case policy:** decide it in the ADR, because M15 and M16 depend on it.
  A lowercase name such as `hello.txt` survives only through long-file-name
  entries or the NT lowercase flags in the directory entry. Otherwise the host
  sees `HELLO.TXT`.
- Create the test image deterministically with a repository-owned host tool or
  committed fixture-generation logic, not an undocumented host dependency.
  The `fatfs` crate is already in the lockfile (through `bootloader`) and can
  build it. Note that FAT32 needs at least 65,525 clusters, which sets the
  minimum image size.

### Acceptance

- `ls` and `cat` operate on known files from the data image.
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

**Harness.** `tools/test-serial.sh` boots each case once, so it cannot test
persistence yet. Extend it with multi-boot cases that run two or more QEMU
boots in sequence against the same data-disk image, checking each boot's
transcript. M16 reuses this.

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
  into testable modules.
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

- Reuse M13 PCI/DMA primitives.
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
- ICMP echo request/reply and a user-space `ping` tool.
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
- **Memory:** a TLS stack and certificate parsing need far more than the
  0.1.0 heap (256 KiB). Confirm that M11's deliberate heap growth covers it,
  and enforce per-connection limits.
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

M11 deliberately implements VFS and RAMFS in the kernel to establish semantics
and a useful vertical slice. Interfaces should be shaped like explicit service
protocols so a later milestone can move policy-heavy filesystem code behind
channel IPC. Do not call Axiom a microkernel while these components remain
kernel resident.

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
