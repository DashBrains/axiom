> Historical build specification through Axiom 0.5.3. See [DEVELOPMENT.md](../DEVELOPMENT.md) for current instructions.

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

Axiom 0.1.0 is released (M0–M6). Since then, M7–M27 are complete, and
the 0.2 to 0.5 horizons are closed. 0.5 routes off the local network,
reaches the real Internet through QEMU's user networking, and downloads
from public HTTPS sites against Mozilla's root store. 0.4 has channel IPC,
long-lived, multi-client user-space services, a network device that hands
raw Ethernet frames to user space, a user-space network service that
configures itself with DHCP, resolves names with DNS, and carries TCP
connections, each on a channel of its own, wall-clock time and hardware
random bytes for user programs, and an HTTP/1.1 client that downloads
`http://` and `https://` resources (TLS 1.3, with the server's
certificate checked against a trust anchor) to the console or saves them
whole to `/disk`. A user-space shell, tools, and a full-screen
editor work over an in-memory file system and a writable FAT32 volume from
a VirtIO data disk, mounted at `/disk`, whose contents survive reboot. The
current system provides:

- x86_64 UEFI boot under QEMU q35, with every kernel mapping in the upper
  half and a 1 GiB user window in the lower half;
- serial diagnostics and a kernel shell, which is also the recovery console;
- exception and panic reporting; every exception taken in ring 3 is contained;
- physical-frame allocation with checked reclamation, kernel paging that only
  adds mappings (with the kernel half frozen once processes exist),
  per-process address spaces with W^X user pages, and a fixed 4 MiB heap;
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
  `wait`, `sync`, `channel`, `send`, `receive`, `wait_any`, `net_send`,
  `net_receive`, `net_info`, `ticks`, `time`, and `random`, all with
  validated handles and pointers; x87/SSE disabled in ring 3;
- wall-clock time (ADR 0028): the CMOS clock, read once at boot by a
  strict, host-tested decoder (`cmos-rtc`), plus ticks, as UTC Unix
  seconds (`abi::time::Civil` converts them); `Unavailable` without a
  valid reading;
- entropy (ADR 0028): RDRAND, passed through with no pool or fallback,
  up to 256 bytes per `random`, `Busy` after 10 failed attempts per
  value and `Unavailable` without RDRAND; QEMU runs
  `-cpu qemu64,+rdrand`;
- interrupt-driven serial input, with blocking console `read`;
- an in-kernel VFS (the host-tested `vfs` crate) with one bounded, writable
  RAM file system, reached only through `File` and `Directory` handles;
- a canonical, reproducible boot archive (`initramfs`, packed by
  `mkinitramfs`) whose programs are installed in `/bin` at boot;
- a `no_std` user runtime (with a one-shot static `Region` in place of a
  heap; programs get a 64 KiB stack and up to 120 pages) and the programs `sh`, `ls`, `cat`, `write`, `edit`, `mkdir`, `rm`,
  `rmdir`, `stat`, `sync`, `wc`, `wcd`, `netd`, `ping`, `net`, `host`, `nc`,
  `fetch`, `date`, `hello`, and `crash`. `sh` passes
  its children the console and base directory with `DUPLICATE`, so they
  can delegate; `usermode sh` in the kernel shell
  starts the user shell, and its `exit` returns;
- bounded PCI discovery, uncached MMIO and permanent DMA windows, and a
  shared VirtIO 1.x core (`virtio-core`: the PCI transport and a split
  virtqueue with several chains in flight and validated completions);
- a polled VirtIO block driver bound to a disposable data disk (writes
  only to the disk whose ID is `axiom-data`);
- a FAT32 backend (`fat32`) mounted at `/disk` through a composite
  namespace with volume-tagged node ids. It writes through in a documented
  order, keeps the FAT's clean-shutdown flag, syncs at defined points, and
  mounts an unclean volume read-only (ADR 0018). `mkfatdisk` builds a
  deterministic 34 MiB test volume (or a nearly-full one), lists it with
  an independent reader, and runs the kernel's structural check on it;
- `edit`, a full-screen editor whose logic (`edit-core`) is host-tested;
  it saves through a temporary file, a rename, and a sync (ADR 0019);
- channels (ADR 0020, ADR 0021): connected pairs of endpoint objects
  carrying up to 256 bytes and 4 handles per message (copied like `spawn`
  grants), 4 messages per endpoint, with `PeerClosed` when the other end is
  gone; endpoints travel in messages under three rules that rule out
  reference cycles; `wait_any` waits on up to 8 endpoints with a timeout
  (`TimedOut`);
- boot services: the kernel shell starts `wcd` and, when a NIC is bound,
  `netd`, keeping their connect endpoints, which `usermode` and `sh` pass
  in grant slots 2 and 3; `wcd` serves up to 7 clients on their own
  channels, and `wc` is its client;
- a polled VirtIO network driver (`virtio-net`; ADR 0022) with fixed pools
  of 16 receive and 16 transmit buffers, serving raw frames through a
  `NetDevice` handle that only the kernel holds and that `wait_any`
  accepts beside channel endpoints;
- the network service (ADR 0024–0026): `netd` holds the `NetDevice`
  handle and runs `net-stack` (Ethernet II, ARP, IPv4, ICMP echo, UDP, a
  TCP client, and DHCP and DNS clients; host-tested and allocation-free),
  taking its address from DHCP and serving 4 clients over channels with
  a versioned protocol (`net-protocol`); up to 2 TCP connections, each a
  channel of its own; its identifiers seeded from `random` (reported by
  `SEED`); `ping`, `net`, `host`, `nc`, and `fetch` are its clients;
- one default route (ADR 0030, N8): on-link destinations directly, every
  other unicast address through DHCP's router; ARP only for next hops;
  `NoRoute` for addresses that are not hosts, and off-link without a
  router;
- `tools/run-qemu.sh --internet` (ADR 0030): the NIC on QEMU's user
  networking (slirp), the real Internet outbound only, for interactive
  sessions; no test uses it;
- `http-client` (ADR 0027), a host-tested, allocation-free HTTP/1.1
  response parser that takes data in pieces and never buffers the body,
  and `fetch <url> [file]`, which saves only complete 2xx responses
  (through `file.part`, a rename, and a sync);
- `tls-client` (ADR 0029, ADR 0031), a host-tested `no_std` library:
  `embedded-tls` for TLS 1.3 (`TLS_AES_128_GCM_SHA256`, `secp256r1`),
  every certificate decision made by `rustls-webpki` through our
  verifier, ECDSA P-256 and P-384 (RustCrypto, portable backends), and
  RSA of 2,048 to 4,096 bits with PKCS#1 v1.5 or PSS (our encoding
  checks on `crypto-bigint`); chains of up to 5 certificates. `fetch`
  speaks `https://` and fails closed without a clock, entropy, or the
  trust anchors in `/disk/etc/anchors` (N7): Mozilla's store
  (`webpki-roots` 1.0.10) and the test roots on the interactive volume,
  the test roots alone in the tests;
- a hermetic test network (ADR 0023): QEMU's `dgram` netdev to
  `tools/netpeer`, a host-side peer at `10.0.2.2` that answers ARP and
  ICMP, runs DHCP and DNS servers (with a malformed response per test
  name), a TCP endpoint with a scripted behavior per port, an HTTP
  server on port 80 with a scripted response per path, and a TLS 1.3
  server on ports 443 and 4431–4445, one certificate behavior per port
  (P-256, RSA, P-384, and deep chains), from a committed test PKI; it is
  also the guest's router, with one
  host behind it (`192.0.2.80`, answering ping, DNS, and TCP), and checks
  that the guest routes;
- 368 host tests and 40 deterministic QEMU cases, five of them
  multi-boot, all run with QEMU's clock pinned to 2024-02-29 12:00:00
  UTC, which also pass in an Ubuntu 24.04 container matching the CI
  runner, with a boot archive identical on both hosts.

No milestone is planned after M27. The direction stated for what
follows is in "Planning notes" below; the next plan starts from it.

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
| 0.4 | Channel IPC between user processes, a user-space network service, and a user program that resolves a name and fetches an HTTP/HTTPS resource (reached) | M17–M25 |
| 0.5 | The network beyond the test peer: routing, the real Internet through QEMU's user networking, and HTTPS to public sites (reached) | M26–M27 |

The primary path was user mode, then filesystem, then IPC, then
networking. `docs/roadmap.md` outlines what follows M27.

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
file before beginning the next one. When a milestone completes a release
horizon, cut that release too (README, "Continuous integration and
releases"): the version, the notes in `docs/releases/`, and the tag, once CI
passes. 0.2 to 0.4 were missed and released late. Remove obsolete planning text; preserve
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
- `cargo fmt --all --check`, `shellcheck tools/*.sh`, and `cargo metadata`;
- `cargo deny check`, the dependency policy in `deny.toml`;
- `cargo clippy --workspace --all-targets -- -D warnings`, repeated for every
  `qemu-test`/`test-*` kernel feature (discovered from
  `kernel/Cargo.toml`), then once with all of them and `lint-all-cases`,
  so dead code in the test code is found (one test image leaves most code
  unused, so a test image does not check it);
- `cargo test --workspace --exclude kernel`;
- `tools/build-image.sh --release`, which builds the user programs (always
  release), packs them into the boot archive, and ships it as the ramdisk;
- `tools/notices.sh`, which writes the third-party notices a release ships
  and fails on a license `about.toml` does not accept;
- the VirtIO drivers' host tests under Miri (`tools/ci.sh miri`);
- `tools/test-serial.sh`.

With a warm cache on an Apple M2 Pro, `checks` takes about 25 s, `miri`
about 6 min, `qemu` about 5 min, and `tools/ci.sh all` about 11 min. From a
cold cache in the Ubuntu 24.04 container, `tools/ci.sh all` takes about
12 min.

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

`tools/test-serial.sh` prints, besides its human-readable `PASS [CASE]` and
`FAIL [CASE]` lines and its final `PASS: all N case(s)` or `FAILED: ...`,
one machine-readable line on stdout when each case finishes:

```
RESULT case=NAME result=pass|fail boots=N status=S seconds=T [reason=TEXT]
```

`boots` is the number of boots that ran, `status` QEMU's exit status for the
last of them (`none` if QEMU did not run, as when the image build fails),
`seconds` the case's wall time, and `reason` (failures only, always last)
the first failure message with newlines replaced by spaces.

The network cases use UDP ports 47201 (QEMU) and 47202 (netpeer). Set
`AXIOM_NET_PORT` to move the pair to that port and the next one, so that
several runs can share a machine; tools/qemu-env.sh reads it once, for
`tools/test-serial.sh` and `tools/run-qemu.sh --net`.

Extend `tools/test-serial.sh`, the README test table, and CI when a milestone
adds a QEMU case. Tests require deterministic timeouts and defined guest exit
paths.

## Engineering notes carried forward

These are hard-won facts from M0–M27. The earlier full list is under "Lessons
carried forward" in `docs/archive/BUILD_SPEC-0.1.0.md`.

- **Adding a QEMU case:**
  1. Add a `test-<name> = ["qemu-test"]` kernel feature and count it in the
     at-most-one check in `kernel/src/tests/mod.rs`.
  2. Success ends in `ExitCode::Success` (status 33). Expected fatal behavior
     ends in the panic path (35). `reboot` exits with 0 under `-no-reboot`.
  3. Add the case to `tools/test-serial.sh`: a row in `session_table` (how
     it is driven, network, data disk, CPU, description; a later boot is a
     `CASE-N` row) and exact line patterns in `check_case`; and to the README
     table. Interactive steps go in `shell_steps`, or in a step list like
     `userland_steps` that waits for the `axiom> ` or `axiom$ ` prompt as
     appropriate (`wait_for_count`) and is named in `drive_guest`.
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
    bounded (today: at most two 256-byte paths, one 1,024-byte transfer,
    or one 1,514-byte frame).
- **Console input (ADR 0012, amended in M11):** a thread that has blocked in
  a console `read` owns the input until it is reaped or killed. The kernel
  shell reads nothing meanwhile.
- **File system (ADR 0013):**
  - Every path is resolved beneath a `Directory` handle (no ambient root);
    the kernel holds the only root handle and delegates it.
  - `vfs::FileSystem` is the node protocol. Mutating operations default to
    `Unsupported`, so a read-only backend implements only what it has.
  - `RamFs` limits: 128 nodes, 2 MiB of data (half the heap), 512 KiB per
    file, and 64 entries per directory. Paths are at most 256 bytes, names
    64, and depth 16.
  - Every failure is all or nothing, and `RamFs::check` verifies the tree.
    Call it at the end of every file-system test.
- **User programs have no heap.** There is no memory-mapping syscall.
  `shell-core` is allocation-free, and programs use static buffers and a
  64 KiB stack. A program's segments, BSS included, must fit in 120
  pages (480 KiB; `abi::process::MAX_PROGRAM_PAGES`; 32 KiB and 96 pages
  until M27, 16 KiB and 48 until M25). Changing either changes a shared
  ABI constant (R5, rule 9). The page limit also bounds the largest
  program file, which must stay under the RAM file system's 512 KiB per
  file (`spawn`'s case makes a file one byte over it).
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
    the windows' page tables (549 → 563), plus the network driver's 18 DMA
    pages when a NIC is attached. Leak baselines are taken after boot, as
    before.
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
  once (it lands in `.bss`: pages, not file bytes). Keep the 64 KiB stack
  for small buffers. Count pages from the ELF program headers against the
  120-page limit.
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
  it releases, within the release batch), `tests::counts` (for kinds whose
  instances come and go), `ObjectKind::ALL`
  and the frozen-number test in `abi`, and the shell's `objects` line.
  M19 forgot the last one at first: the per-kind counts no longer added up
  to the total, and only the interactive smoke test showed it.
- **Checks repeated for safety hide each other from mutation tests:**
  `receive` checks `READ` before validating memory and again under the
  lock, so only removing both is observable. Record such pairs.
- **State in the kernel that rules depend on needs tests in both
  directions (M18).** The endpoint-transfer counts (`holds`, `queued_in`)
  were first tested only where they rise; mutations that never lowered
  them passed. Test that each count comes back down on every path that
  lowers it (receive, destruction).
- **Proving which path a program took:** make the other path impossible.
  `wc` was shown to use the running service by leaving it exactly one free
  ring-0 stack, so starting its own `wcd` would have failed.
- **Boot services change the interactive images only.** The kernel shell
  starts them, so `objects` and `mem` in the `shell`, `userland`, and
  `service` cases include the service; kernel-test images (which keep
  exact baselines, such as `spawn`'s "every ring-0 stack") start none
  unless a test calls `services::start`.
- **Every timeout in the ABI is relative.** User programs could not read
  the tick count until `ticks` (27, M20); deadlines stay relative.
- **Check a simulated device against the real one (M19).** The first
  `virtio-net` accepted only `num_buffers == 1`, as the specification
  suggests, and its simulated device agreed; QEMU leaves the field 0
  without mergeable buffers, so every real frame was dropped. The boot
  line's counters (`dropped`) showed it at once. Print a driver's
  counters at boot and in `devices`, and run the QEMU path before
  trusting host tests of device-written fields.
- **A pool test must look at the whole pool at once (M19).** A test that
  reads frames one at a time returns a buffer on each read, so a buffer
  that was never re-posted is replaced before anyone notices; the mutation
  that skipped the re-post passed. Fill the pool, then check its size,
  then drain it.
- **No sentinels in a virtqueue's free chain.** Once several chains are in
  flight, descriptor 0 can sit in the middle of one, so a chain walk
  cannot stop at `next == 0`. `virtio-core` keeps each chain's length in
  driver memory and never reads the device-visible table back.
- **The test network (ADR 0023):**
  - `prepare_network_args` (`tools/qemu-env.sh`) gives the NIC and link.
    `tools/test-serial.sh` attaches them to the sessions `needs_network`
    lists (every case with a NIC), builds `netpeer`, starts it before
    QEMU with the case's time limit (and `--lease` or `--dns` where a
    case needs them), and afterwards sends it a quit frame
    (`netpeer --quit`) behind any frames still queued, so the peer
    handles them and logs its totals; it kills the peer only if that send
    fails.
  - The peer's log (`target/test-netpeer-<session>.log`) is checked with
    `expect_peer_lines`, and `expect_clean_peer` fails on any `bad`,
    `unexpected`, or `other` line.
  - `tools/run-qemu.sh --net` does the same for an interactive session
    (log `target/netpeer.log`).
  - **Ubuntu's OVMF talks first.** Its built-in VirtIO network driver
    sends one or two IPv6 neighbor solicitations on some boots, before
    the kernel resets the device; `romfile=` does not stop them, and
    neither did OVMF's PXE switches. `netpeer` logs foreign frames before
    the guest's first as `before the guest: …`. It is rarer on macOS
    (first seen there in M26, in `route`) but happens on both: run new
    network cases in the container several times.
  - **Commands ride in the guest's own traffic.** `netpeer` acts on echo
    data starting `axiom:` (`malformed`, `ping-me`, `silent`, `quit`),
    sending its frames before the reply. QEMU's `dgram` link keeps order,
    and `netd` reads up to 16 frames per wake, so by the time the reply is
    delivered, every frame before it has been processed. Extend the same
    way for M21–M22 (for example, DNS answers chosen by the query name).
- **Testing a user-space service from a test kernel (M20):** start it
  with `services::start(Service::…)` (test images start none), give a
  proxy its connect endpoint, and speak its protocol through the proxy.
  `services::process` and `process::thread_slot` give its thread, so
  `scheduler::switch_ins` can show it is idle. Compare against a busy
  baseline in the same test, so the check is shown to measure something.
- **A protocol layer as a pure state machine (M21).** DHCP and DNS take
  bytes and `now` and return the next message to send; `netd` does the
  sending. That made every retry, deadline, and refusal host-testable
  with simulated time, and let `netpeer`'s tests run the guest's own
  clients against its servers. Do the same for TCP.
- **A test case that adds an option can fail for the wrong reason
  (M21).** The "gap in the mask" case appended a second mask, so it was
  refused as a repeated option and never tested the gap; only a
  mutation showed it. Malformed inputs must differ from a valid one by
  exactly the defect they name.
- **Retries that land on a deadline make counters nondeterministic.**
  A query resent at the same tick its deadline passed was sent or not
  depending on the loop's order; the resolver now sends nothing at or
  past a deadline. Check exact counters only where every timer is
  ordered.
- **Never run a side copy while a mutation script edits the tree
  (M21).** A container copy taken during a mutation run built a
  mutated `netd`; its `dns` case hung, and cargo never rebuilt it. A
  mutation run killed midway also left a mutated file behind. Run
  mutations alone; afterwards grep the tree for the mutations' text and
  compare the boot archive with a clean build. Give hang-prone mutations
  a time limit that kills the test binary too (`perl -e 'alarm N'` kills
  only `cargo`).
- **Long runs outlive the tool's 30-minute background limit.** Split
  mutation lists, or set a longer timeout.
- **The first endpoint a client sends can be `Busy` (M22).** Right after
  a connect request, the client's channel's other end is still in the
  connect endpoint's queue, and the transfer rules (X5) refuse to send
  an endpoint to it until the service takes the message. CI caught `nc`
  failing this way once. Clients retry such a request briefly (as `nc`
  does), or make a plain request first.
- **A large service state is a constant static (M22).**
  `Option::insert(value)` and `*self = Self::new()` build the value on
  the stack first; `netd` (32 KiB of state) is a
  `Static::new(Service::EMPTY)` filled in place, and big structures
  (`tcp::Connection`) are reset field by field. A constant that is not
  all zeros lands in `.data`, which costs file bytes.
- **A channel has no "room again" wake.** A service that waits for a
  client's queue to drain (TCP delivery, the final `CLOSE`) retries every
  tick, and cannot see a client close a channel it is not reading (a
  blocked cancellation is noticed only when something else times out).
- **Run the smoke test with real programs against the peer.** M22's
  found the peer flagging normal TCP (data in flight when a RST arrives)
  as an error; the peer's checks must accept every legal race.
- **Kill a hung mutant's whole process group.** `perl -e 'setpgrp(0,0);
  $SIG{ALRM} = sub { kill(-9, getpgrp()) }; alarm N; system(@ARGV)'`
  kills the test binary too; M21's `alarm` + `exec` left it running.
- **Run a program as `usermode` does, from a test kernel (M23).**
  `loader::start_program(name, args)` grants exactly what `usermode`
  grants, so the network service reaches slot 3 only when both boot
  services run (`services::start` for each). Poll `process::try_wait` with
  a tick deadline and `kernel_yield`, and print a newline after each run,
  since a program's last line may not end one. Check its saved files
  twice: through the proxy in the kernel, and with `mkfatdisk --list` and
  `--check` on the host (a `fat-rw` data disk).
- **The archive can differ between hosts through `core` (M23).**
  rustc writes `core`'s panic locations as `/rustc/<commit>/…`, then,
  with `rust-src` installed, translates them to the local toolchain path.
  `fetch` was the first program to keep such a location, so its bytes
  differed between macOS and the container.
  `-Ztranslate-remapped-path-to-local-path=no` in `.cargo/config.toml`
  (for `x86_64-unknown-none`) keeps the `/rustc` form. Cargo's
  `trim-paths` was rejected: it changed `edit`'s code on Linux only (M25
  found why; see below). When the archives differ, compare the programs
  one by one, then `strings` and a disassembly of the one that differs. A
  toolchain update must recheck the flag.
- **A mutation that panics points at panicking code (M23).** Raising the
  HTTP head limit past its buffer made the parser panic on indexing
  rather than fail a test. User-space parsers use `get`/`get_mut` too, so
  the buffer itself is a second bound.
- **Saves of downloaded data:** `fetch` writes `file.part` with
  `EXCLUSIVE` (so it never writes into an existing file), renames it over
  `file` only after a complete response, syncs, and removes it on
  failure. Reuse this for anything written from the network.
- **Every test session runs on a pinned clock (M24).** `-rtc
  base=2024-02-29T12:00:00,clock=vm` makes dates deterministic (a leap
  day: `date` prints `2024-02-29 12:0x:xx UTC`), and `clock=vm` advances
  the RTC with QEMU's virtual clock, the one the kernel's ticks follow, so
  a loaded host cannot make the two drift apart; `run-qemu.sh` uses the
  host's clock. Anything with dates (certificates) must be valid around the
  pinned date for the tests and around today for the smoke test.
- **The same image on another machine (M24).** The `clock` case boots
  its image twice; `test-serial.sh` gives the second session (`clock-2`)
  different QEMU arguments (`-cpu qemu64`, no RDRAND), and the test
  branches on what it finds while the harness checks which branch ran.
  A multi-boot case that does not keep a writable disk must map its
  later sessions to a disk before the `*-[2-9]) keep` rule.
- **Hardware that never fails in QEMU (M24).** QEMU's RDRAND never runs
  dry, so the retry bound is shown by test-kernel-only injected failures
  (`entropy::fail_next`), as M20 injected device failures. Say in the
  status which failure paths only injection exercises.
- **A mutation that changes nothing is a mutation bug.** One M24
  mutation removed a `?` only on the first line of a multi-line
  expression, so the error still propagated and it was "not caught".
  When a mutation survives, check that it changed behavior before
  concluding the tests have a gap.
- **A new error code breaks exhaustive matches** (`edit-core`'s message
  table). That is intended: each program decides what to tell the user.
- **Toolchain notes:** in the pinned nightly, `core::arch::x86_64::__cpuid`
  is safe, and atomics' `fetch_update` is deprecated in favor of
  `try_update`.
- **The firmware's memory map moved with the CPU model (M24).** With
  RDRAND, OVMF's map in the smoke test had 123 regions instead of 105;
  frames in use were unchanged. Never assert on firmware details.
- **Cargo's crate metadata depends on the host (M25).** Cargo hashes the
  host triple into the `-C metadata` of build scripts and proc macros,
  and from there into every crate above one: every program (each has a
  `build.rs`) and crates like `heapless`. Symbol hashes come from it, and
  rustc orders generic instances by symbol name, so code differed between
  macOS and Linux (`edit` by chance in M23, `fetch` in M25).
  `tools/build-image.sh` builds through `tools/rustc-stable-metadata.sh`,
  a `RUSTC_WRAPPER` giving target crates a hash of host-independent
  inputs, and remaps the cargo home in registry crates' panic locations
  (ADR 0029). Cargo does not fingerprint the wrapper: after changing it,
  remove `target/x86_64-unknown-none`. A plain `cargo build` of a program
  is still host-dependent; compare archives built by `build-image.sh`.
- **RustCrypto picks SIMD at run time (M25).** Ring 3 has no SSE, so AES,
  GHASH, and SHA-2 are forced to portable backends (`--cfg
  aes_force_soft`, `--cfg polyval_force_soft`, `sha2`'s `force-soft`),
  and LLVM crashed compiling some SIMD paths for this target. Any new
  cryptographic crate needs the same check: search the program's
  disassembly for `xmm`, `ymm`, `pclmul`, `aesenc`, and `sha1rnds4` or
  `sha256rnds2`.
- **Measure a program's stack (M25).** The first HTTPS fetch overflowed
  the 16 KiB stack into its guard page (a contained page fault). Find the
  need by shrinking `STACK_PAGES` until a case fails (20 KiB failed, 24
  passed), and bound recursion (certificate path building) at the
  measured depth.
- **Extra test files get their own disk kind (M25).** Adding
  `/disk/etc/anchors` to every volume broke the nearly-full volume's
  exact cluster arithmetic (`edit`, `fat-write`) and the fixture's
  listings. Sessions that need extra files use a kind of their own
  (`fat-tls`); the shared volumes stay as they are.
- **Committed test keys are made once (M25).** `tools/netpeer/certs/make.sh`
  makes the test PKI with random keys, so it runs only deliberately and
  its output is committed; a host test checks the committed anchors
  against `ca.der`. The valid certificates' windows (2024-01-01 to
  2036-01-01) cover the pinned date and today.
- **Tests shorter than a timer never see it fire (M25).** ARP entries
  expire 60 s after they are learned, and no test case lives that long.
  A window update lost to an expiry (M22's code, fixed in M25) showed
  only in the smoke test, where fetches 15 or 20 s apart lined an expiry
  up with a transfer. To reproduce such a race, shorten the timer in a
  scratch build, but not below what retransmission needs: a 6-tick
  expiry broke every handshake and showed nothing. A segment `netd`
  cannot send is lost, so anything without a retransmission timer must
  be owed again (`Connection::not_sent`); and a test peer that sends
  must probe a closed window.
- **A QEMU that ignores SIGTERM hangs the run (M25).** Once on macOS,
  `sched`'s QEMU printed nothing and survived the watchdog's SIGTERM; the
  run ended only at the tool's 60-minute background limit. Give full
  runs a 2-hour limit, and watch for a log that stops growing.
- **Adding a capability flips tests that asserted its absence (M26).**
  `netd`'s case pinged `10.0.3.1` and `8.8.8.8` to show "no route", and
  the `ping` session did the same; with routing they went to the router.
  Search the tests for the old refusal (`NoRoute`, "not on the local
  network") before running them, and keep each check's meaning (now:
  addresses that are not hosts).
- **A test peer that plays several hosts keeps its old log lines (M26).**
  `netpeer`'s far host adds its address to its lines (`icmp echo request
  to 192.0.2.80 …`, `tcp syn to 192.0.2.80:7 …`) and leaves the peer's
  own lines unchanged, so no earlier case's patterns changed.
- **A check that a frame went to the right place belongs to the peer.**
  The guest cannot see its own frames' MACs; `netpeer` reports any IPv4
  frame not sent to the router's MAC, ARP for an off-link address, and
  on-link traffic sent to the router, and every case fails on `bad`.
- **Measure the real network before predicting it (M26).** The plan
  expected public HTTPS refused for its unknown issuer; every site sends
  3–4 certificates, so the chain bound refused them first. `openssl
  s_client -showcerts` (with the guest's own suite, group, and signature
  algorithm) on the host shows what a server sends.
- **The Internet is smoke-only (M26).** Remote sites fail on their own
  (`neverssl.com` timed out from the host as well), so `--internet`
  results go in the status, never in a check. Drive such a session with
  timed stdin (lines ending in `\r`, then Ctrl-A x to quit) and a
  whole-process-group time limit.
- **A crate's test dependencies can reach the target build (M27).**
  Under per-package feature resolution (ADR 0001), dev-dependencies of
  `tls-client` that turned on other features of crates `fetch` also uses
  (the `rsa` crate's `std` and `digest`'s `alloc`, `webpki-roots`'s
  `rustls-pki-types`) made the workspace build compile `fetch`'s crates
  with `std`, or link two variants of one crate (`expected X, found a
  different X`). Per-package builds still passed; only `cargo clippy
  --workspace` and `cargo test --workspace` failed. Put such tests in a
  host-only package (`netpeer`), with the target crates' own features
  (`tls_client::sha2`), and run the workspace commands before trusting
  a new test dependency.
- **Run the guest's library against the real thing on the host (M27).**
  A scratch crate outside the workspace, running `tls-client` over a
  `std` TCP stream with `embedded-tls`'s `log` feature, found in minutes
  why Meta's servers failed (a handshake message split across records);
  the same probe measured 32 of 35 sites. Never turn such features on in
  the workspace.
- **Size probes need inputs the compiler cannot see (M27).** Probes
  built to compare crates' code size folded to nothing: constant inputs,
  then lengths (a key of 600 bytes, or a multiple of 3) that can never
  parse. Read inputs, lengths included, with `read_volatile` and store
  the result with `write_volatile`, then check the disassembly.
- **A mutation that survives can mean the test cannot build the bad
  case (M27).** Skipping PSS's zero-padding check and `s < n` survived
  every test: no test signed an encoding with nonzero padding, or tried
  `s + n`. Signing hand-built encodings with the raw private key, and
  adding the modulus to a valid signature, caught both.
- **OpenSSL rounds odd RSA sizes (M27).** `genpkey` with 2,049 bits gave
  2,048; the 8n + 1-bit test key was made with the `rsa` crate in a
  scratch crate and committed (`make.sh` keeps it).
- **Public certificates as fixtures need their capture time (M27).**
  Leaves expire within months; the tests verify the committed chains at
  the moment they were captured.
- **Raising an ABI limit can break a test's setup (M27).** 128 program
  pages would have made `spawn`'s oversized file larger than the RAM file
  system allows; 120 keeps it meaningful.
- **Handle transfer copies.** A test that sends a handle and expects its
  peer to see `PeerClosed` once the receiver closes it must close its own
  copy first (M20 got this wrong at first).
- **Boot services are a table** (`process::services::Service`): a new
  service needs its program, its grants, an availability rule, and a
  slot or another way to be reached. All 4 grant slots are now taken for
  programs started by the shells (console, directory, two services), and
  slots are positional.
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
  the Mac's disk, and in M25 a full disk crashed the machine twice. Check
  `df` first (about 3 GB per run), and afterwards delete the copy and its
  cargo home. Compare `sha256sum target/initramfs.img` with the macOS
  build: the archive must be identical across hosts. The container needs
  `git` and the repository's `.git` (the layout check uses `git ls-files`).
  Never copy a tree *with* `target/` for a side run: `cp` gives the copied
  artifacts new timestamps, cargo trusts them over the sources, and the
  build uses stale crates.

## Current roadmap

| Milestone | Outcome | State |
|---|---|---|
| M7 | Ring 3, contained faults, and validated `int 0x80` syscalls | Complete (`54c666b`) |
| M8 | Workspace-built static ELF `hello` loaded from ramdisk | Complete (`4a3d45e`) |
| M9 | First-class process/address-space objects and per-process resources | Complete (`68059de`) |
| M10 | Preemptive user scheduling and blocking waits | Complete (`0b97f12`) |
| M11 | VFS and writable RAM filesystem with file-handle syscalls | Complete (`9ac0b7b`) |
| M12 | Initramfs userland, program lookup, and user-space shell/tools | Complete (`cab037d`) |
| M13 | PCI discovery, DMA primitives, and VirtIO block device | Complete (`276f478`) |
| M14 | Read-only FAT32 on a separate data disk | Complete (`021e55c`) |
| M15 | Writable FAT32 with persistence and recovery rules | Complete (`e6a07fc`) |
| M16 | User-space text editor | Complete (`6ab4a09`) |
| M17 | Channel IPC with handle transfer, proven by a user-space service | Complete (`bfa516b`) |
| M18 | Waiting on several channels, endpoint transfer, and a multi-client service | Complete (`7cd4baf`) |
| M19 | VirtIO network device, bounded packet buffers, and frames for a user-space service | Complete (`3583232`) |
| M20 | Network service: Ethernet, ARP, IPv4, and ICMP (`ping`) | Complete (`4d3e4b2`) |
| M21 | Network service: UDP, DHCP, and DNS | Complete (`444ce33`) |
| M22 | Network service: TCP client | Complete (`0e65e14`) |
| M23 | HTTP client and curl-like user program | Complete (`e17cc9a`) |
| M24 | Wall-clock time and entropy for user space | Complete (`cf57ece`) |
| M25 | TLS, certificate validation, and HTTPS | Complete (`d70116a`) |
| M26 | Reaching the Internet: routing and QEMU's user networking | Complete (`75538b2`) |
| M27 | HTTPS to public sites | Complete (`21d829d`) |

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
`git show 6c99006:docs/BUILD_SPEC.md`, M18 in
`git show b611249:docs/BUILD_SPEC.md`, M19 in
`git show ef889ec:docs/BUILD_SPEC.md`, M20 in
`git show 2afbc7b:docs/BUILD_SPEC.md`, M21 in
`git show 37d2132:docs/BUILD_SPEC.md`, M22 in
`git show f5444f9:docs/BUILD_SPEC.md`, M23 in
`git show b9f5deb:docs/BUILD_SPEC.md`, M24 in
`git show 8131c3a:docs/BUILD_SPEC.md`, M25 in
`git show 91a71c3:docs/BUILD_SPEC.md`, M26 in
`git show 2b0e204:docs/BUILD_SPEC.md`, M27 in
`git show ac07d59:docs/BUILD_SPEC.md`, and M0–M6 in
`docs/archive/BUILD_SPEC-0.1.0.md`.

| Milestone | Result | Record |
|---|---|---|
| M7 — ring 3 and syscalls | Upper-half kernel layout; user window in level-4 entry 1; ring-3 GDT segments and a guarded `RSP0` stack; `int 0x80` trap gate (`write`, `exit`); validated handles and pointers; every CPL-3 exception contained; per-context handle table fed by `delegate_to`; QEMU cases `user` and `user-negative` | ADR 0009, invariants U1–U9, I8 |
| M8 — static ELF program | `user-hello` (static `ET_EXEC` at `0x80_1000_0000`) shipped as the ramdisk; `elf-check` validator (24 host tests); validate-then-map loader with R/RX/RW page kinds and zeroed BSS; `usermode` runs the ELF; QEMU cases `elf` and `elf-malformed` | ADR 0010, invariants U10–U12 |
| M9 — processes and address spaces | Checked frame free list and frames-in-use accounting; per-process level-4 tables sharing a frozen kernel half; `object-arena` (reference-counted, generation-checked `ObjectId`s); `spawn`/`wait`/`close` with the kernel as parent (grants passed as entry arguments); pool of 8 guarded ring-0 stacks; `close`/`duplicate`/`yield` syscalls; QEMU cases `process` (50 leak-free cycles) and `handles` | ADR 0011, invariants F2/F4/F6, P6/P7, O1–O5 |
| M10 — preemptive scheduling | Per-thread kernel contexts on each ring-0 stack; the boot context as the kernel thread; ring-3-only preemption; deferred reaping; kill; `process::start` and non-blocking `try_wait` (the shell's `usermode` no longer blocks); COM1 receive interrupt into a 256-byte ring; `read` (6) and `sleep` (7) block, `yield` (5) yields; x87/SSE disabled for ring 3; QEMU cases `sched` and `input` | ADR 0012, invariants S1–S7, C1, I1 |
| M11 — VFS and RAM file system | `vfs` crate (`FileSystem` node protocol, path normalization, namespace functions, `OpenFile`, bounded `RamFs`; 22 host tests); `File` and `Directory` kinds; error codes 7–14; syscalls 8–16, with `read`/`write` on files; a root directory boot handle; heap 256 KiB → 2 MiB; the syscall proxy; QEMU cases `fs` and `fs-negative` (67 checks). Also fixed M10's console-input ownership (found in the Linux container) | ADR 0013 (ADR 0012 amended), invariants V1–V6 |
| M27 — HTTPS to public sites | A review first, measured against 35 sites with the guest's own parameters (one suite and group suffice; RSA and P-384 needed; 2–4 certificates sent); `p384` 0.13.1; RSA (2,048–4,096 bits, PKCS#1 v1.5 and PSS) on `crypto-bigint` with RFC 8017's encoding checks written here (the `rsa` crate rejected: a heap, 73 KB); the handshake takes ECDSA with the curve's hash and RSA-PSS; up to 5 certificates; Mozilla's store via `webpki-roots` 1.0.9 in the `AXTA` v2 anchors file (name constraints) on the interactive volume (`fat-web`); by measurement a 64 KiB stack and 120-page programs; `netpeer`'s RSA, P-384, and deep-chain ports (4440–4445), RSA cross-checked against `ring`, seven public chains as fixtures; QEMU case `https` 14 checks in boot 1; Meta's split handshake messages refused | ADR 0031 (ADR 0029 amended), invariant N7 |
| M26 — routing and the real Internet | One default route in `net-stack` (`Config::next_hop`: on-link directly, otherwise DHCP's on-link router; no route for non-host addresses or without a router; ARP only for next hops); `netd` configures the router and refuses `OPEN` with no route; `run-qemu.sh --internet` on QEMU's user networking; `netpeer` as the router with a host behind it (`192.0.2.80`: ping, DNS, TCP) checking every frame's MAC and every ARP request, and `--dns`; QEMU case `route` (15 checks); the smoke test reached the Internet (DHCP, DNS, ping 1.1.1.1, `fetch http://example.com`, google.com's redirect), and public HTTPS is refused by the chain bound | ADR 0030 (ADR 0023–0027 amended), invariant N8 |
| M25 — TLS and HTTPS | A dependency review before any code (`embedded-tls` 0.19.0, with `rustls-webpki` 0.103.15 deciding every certificate through our verifier, and RustCrypto on portable backends; `ring`, `aws-lc-rs`, and `rustls-rustcrypto` rejected); `tls-client` (TLS 1.3 with one suite, group, and signature scheme; chains of at most one intermediate; the `AXTA` v1 anchors file; 6 host tests); `fetch https://`, failing closed without a clock, entropy, or anchors, with refusals by reason and `close_notify` required for close-delimited bodies; by measurement, a 32 KiB user stack, 96-page programs, a 4 MiB heap, and a 2 MiB RAM budget; `netpeer`'s TLS server (`rustls` with `ring`) on 443 and 4431–4439 with a committed test PKI; host-independent crate metadata for an archive identical across hosts; a lost TCP window update fixed (`Connection::not_sent`, `netpeer`'s zero-window probe); QEMU case `https` (two boots: 12 checks with RDRAND, 3 without) | ADR 0029 (ADR 0014, 0026 amended), invariant N7 |
| M24 — wall-clock time and entropy | `cmos-rtc` (bounded, agreeing CMOS readings; strict BCD/binary, 12/24-hour, century decoding; 7 host tests against a simulated chip and every register value); the clock read once at boot plus ticks; `time` (28) and `Unavailable` (error 20); `abi::time::Civil` (3 host tests, every day 1970–2200); RDRAND under `arch` with 10 attempts per value, `random` (29), up to 256 bytes, all or nothing; `-cpu qemu64,+rdrand` and a pinned clock for every test session; `netd` seeded from `random`, with `SEED` (protocol operation 8); `date`; QEMU case `clock` (two boots: 11 checks with RDRAND, 7 without) | ADR 0028, invariants D7–D8 |
| M23 — HTTP client and `fetch` | `http-client`, a `no_std` library: `http://` URLs, the one GET request, and an incremental response parser emitting events (a 4 KiB head, 32 header lines, a 64-byte chunk line, a caller's body limit; one source for the body's length; truncation and excess data refused; every error final; 7 host tests, including every split and 30,000 damaged responses); `fetch <url> [file]` (5 s connect and idle timeouts, a 16 MiB body, redirects reported, saves through an exclusive `file.part`, a rename, and a sync); `netpeer`'s HTTP server on port 80, one behavior per path; `-Ztranslate-remapped-path-to-local-path=no` for an archive identical across hosts; QEMU case `http` (13 checks, with host checks of the saved files) | ADR 0027 (ADR 0014, 0023 amended), invariant N6 |
| M22 — TCP client | `net-stack::tcp`, a client-only state machine (strict parsing, the RFC 9293 acceptability test, RST only at `RCV.NXT` and challenge ACKs, in-order receiving bounded by a 4 KiB buffer, sending within window and MSS, one retransmission timer with backoff and a bound, bounded zero-window probes, `TIME-WAIT`; 14 host tests); `net-protocol` version 1 extended (`OPEN` carrying the connection's own channel, `CONNECTIONS`, statuses 13–14, `stream` messages); `netd` with 2 connections and 4 clients, backpressure both ways, cancellation by closing; `nc`; `netpeer`'s scripted TCP endpoint; QEMU case `tcp` (20 checks) | ADR 0026 (ADR 0023, 0024 amended), invariant N5 |
| M21 — UDP, DHCP, and DNS | `net-stack` UDP (checksums, 8 bound ports), an unconfigured interface taking only UDP broadcasts, and reconfiguration; a DHCP client (RFC 2131 states, bounded retries, strict replies, unicast renewal, broadcast rebinding, expiry) and a DNS client (random IDs and ports, ordered checks, mismatches ignored, backward-only compression, CNAMEs, an 8-entry TTL cache, a per-client resolver) as host-tested state machines (30 host tests); `net-protocol` version 1 extended (`CONFIG`, `RESOLVE`, statuses 8–12); `netd` configured by DHCP; programs `net` and `host`; `user_runtime::Static`; `netpeer` DHCP and DNS servers with one name per malformed response; QEMU case `dns` (21 checks) | ADR 0025, invariant N4 |
| M20 — the network service | `net-stack` (Ethernet II, ARP with 8 entries, coalescing, retries, negative caching, and LRU eviction, IPv4 with ordered validation and no fragments, ICMP echo; drops counted by 7 reasons; 11 host tests including 28 malformed frames and 20,000 damaged ones); `net-protocol` version 1 (`STATUS`, `PING`, typed statuses; 5 host tests); `netd`, a boot service holding the device (6 clients, one request each, a failed device probed, not spun on), started only with a NIC; `ping`; `NETWORK_SLOT` (3); `ticks` (27); `netpeer` as `10.0.2.2` with ARP, echo, guest-frame checks, and commands; QEMU cases `netd` (29 checks) and `ping` | ADR 0024 (ADR 0023 amended), invariants N1–N3 |
| M19 — VirtIO network device and frames | `virtio-core` (shared modern transport, split virtqueue with several chains in flight and validated completions; 6 host tests), with `virtio-blk` moved onto it unchanged; `virtio-net` (VERSION_1 and MAC only, 16 + 16 buffers of 2 KiB in 18 DMA pages, frames of 14–1,514 bytes, bad metadata dropped and re-posted, reset on ring violations; 10 host tests against a simulated device); polling on use, with `wait_any` waiters re-polling every tick; the `NetDevice` kind (10), held by the kernel and delegated; `net_send` (24), `net_receive` (25), `net_info` (26); `tools/netpeer` on QEMU's `dgram` netdev; QEMU case `net` (28 checks) | ADR 0022, ADR 0023, invariant D6 |
| M18 — multi-source waits, endpoint transfer, services | `wait_any` (23) over up to 8 endpoints with a relative timeout (`TimedOut`, error 19); endpoint transfer under three rules (not into its own queue, no endpoints in the sent endpoint's queue, destination not queued), with per-endpoint counts, provably acyclic and one level deep; release batch 72; boot services started by the kernel shell, reached through `SERVICES_SLOT` (2), reported and closed when they end; `wcd` serving 7 clients at once and disconnecting slow ones; `wc` connecting through slot 2; QEMU case `services` (42 checks) | ADR 0021, invariants X5–X7 |
| M17 — channel IPC and a first service | Channel endpoints as arena objects linked by generation-checked ids; `channel` (20), `send` (21, never blocks, `Busy` when full), `receive` (22, blocks; `PeerClosed`, error 18); 256-byte, 4-handle messages, 4 per endpoint, queues allocated at creation (`kernel/message-queue`, host-tested); handle transfer with `spawn`'s rules, all-or-nothing receive, queued handles released with their endpoint; endpoints not sendable (no cycles); `Block::Message` with per-slot wake flags; `wcd` service and `wc` client; `sh` grants `DUPLICATE`; QEMU cases `ipc` (49 checks) and `service` | ADR 0020, invariants X1–X4 |
| M16 — user-space text editor | `edit` (`user-edit`) with host-tested `edit-core` (text buffer, escape-sequence decoder, ANSI frames on a fixed 80x24 terminal, editing state machine, load/save through a `Storage` trait; 29 host tests); a static 64 KiB buffer through `user_runtime::Region`; saves via an exclusive temporary file, a rename, and a sync, leaving the file unchanged on failure, with distinct `NoSpace`/`Io`/`Unsupported` messages; a two-step quit for unsaved changes; raw-key harness steps; QEMU cases `edit` (29 checks, kernel-injected keys, full-disk, failing-device, and read-only saves) and `editor` (two interactive boots) | ADR 0019, invariant R6 |
| M15 — writable FAT32 and persistence | `fat32` writes in a documented order (overwrite, extend, create with long names and aliases, truncate, delete, `mkdir`/`rmdir`, rename with replace and directory moves), mirrored FATs, FSInfo marked unknown, an exact free count, and a structural `check`; the FAT clean flag, read-only mounts of unclean volumes, and degraded volumes after failures; `Busy` for open nodes; `sync` (19), with syncs on the last close of a written file, namespace changes, and `reboot`; programs `rm`, `rmdir`, `sync`; `mkfatdisk --nearly-full` and `--check`; multi-boot harness cases with host checks between boots, and a per-boot UEFI variable store; QEMU cases `fat-write` (63 checks plus an unclean read-only boot) and `persist` (the acceptance) | ADR 0018, invariants V12–V15 |
| M14 — read-only FAT32 | `fat32` crate (validated boot sector, classified FAT entries, whole-chain checks, 4,096-slot directories, long names and NT case flags, a heap sector cache; 13 host tests on `fatfs` images, including 600 fuzz rounds); `vfs::Mounted` with volume-tagged 64-bit node ids; `/disk` mounted read-only at boot; errors `Io` (16) and `Corrupted` (17); `mkfatdisk` (deterministic volume, `--list` for host inspection); QEMU cases `fat` (44 checks) and `disk` (interactive acceptance) | ADR 0017, invariants V7–V11 |
| M13 — PCI, DMA, VirtIO block | `pci` crate (bounded enumeration, BARs, capabilities; 7 host tests) with configuration mechanism #1 under `arch`; uncached MMIO window refusing RAM; permanent DMA window; `virtio-blk` crate (modern transport, split queue, validated completions, reset on timeout or malformed completion; 12 host tests against a simulated device); `kernel/src/devices` (boot scan, binding, polled `read`/`write`/`flush`, `axiom-data` write gate); `mkdatadisk` fixture disk attached fresh per run; shell `devices` and `sector`; QEMU case `block` (46 checks) | ADR 0016, invariants D1–D5 |
| M12 — userland and user shell | Canonical `initramfs` archive and `mkinitramfs` packer (11 host tests), installed in `/bin` at boot; user `spawn` (17) and `wait` (18) from a `File` handle, `InvalidImage` (15); entry arguments in `r8`/`r9`; `user-runtime` and programs `sh`, `ls`, `cat`, `write`, `mkdir`, `stat`, `hello`, `crash`; `shell-core` quit, fallback, and one line per poll; `usermode <program> [args]` with a foreground child owning input; QEMU cases `spawn` (45 checks) and `userland` (interactive acceptance) | ADR 0014, ADR 0015, invariants R1–R5 |

What the next plan inherits from M27:
- **HTTPS works with most public sites** (32 of 35 measured), with
  three refusals by design or by dependency:
  - handshake messages split across records (Meta's servers):
    `embedded-tls` 0.19.0, its latest release, cannot reassemble them;
  - TLS 1.2-only servers;
  - one suite and one group, which every measured site accepted.
- **Trust:** Mozilla's store changes only when `webpki-roots` is updated
  deliberately; no revocation, Certificate Transparency, or
  distrust-after dates. Our RSA encoding checks are unaudited (ADR
  0031).
- **Memory:** every program has a 64 KiB stack and up to 120 pages
  because `fetch` needs them (114 pages); the heap is 4 MiB and the RAM
  budget 2 MiB.
- **Output is the serial console only** (COM1): the framebuffer the
  bootloader maps is unused.
- **Releases:** v0.1.0 to v0.5.3 are published (v0.2.0 to v0.4.0 after the
  fact, from release branches; v0.5.1 is the cleanup, and v0.5.2 and v0.5.3
  are patches, none of them a milestone); GitHub CI passed on M27, the
  cleanup, and the patches.
- **ABI numbering (rule 9):** unchanged by M27: the next syscall is 30,
  the next error code 21, the next object kind 11; the service
  protocol's next operation is 9 and its next status 15.

---

## Planning notes

### Why filesystem precedes networking

Filesystem work creates visible utility sooner and is required by the editor,
TLS trust store, and downloaded files. Networking also depends on new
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

M17 showed what that needs first, and M18 added it: a service waits on
several sources at once (`wait_any`), each client gets its own channel
(endpoint transfer, without reference cycles), and programs reach a boot
service through a connect endpoint in grant slot 2. M19 added the driver
and the `NetDevice` handle, which `wait_any` accepts beside channels, and
M20 the service itself: `netd`, holding the handle and reached through
grant slot 3, with Ethernet, ARP, IPv4, and ICMP in user space. M21 added
UDP, DHCP, and DNS to it, and M22 a TCP client with a channel per
connection, still with no kernel change. M23 added HTTP as a library
(`http-client`) and a program (`fetch`), again with no kernel change, and
M25 TLS (`tls-client`), with only memory constants changed in the
kernel. M26 added routing in the service, with no kernel change.

Protocol parsing above TCP stays in user programs and libraries: the HTTP
client (M23), and TLS and certificate validation (M25, M27). The
kernel's exposure ends at raw frames.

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

### After 0.5: toward a proper OS (stated after M26)

The direction given for what follows the Internet milestones: make the
kernel a proper operating system, starting with output beyond the serial
console (a screen). `docs/roadmap.md` now outlines the stages to 1.0.

### Git removed (after M25)

From the original plan until M25, the roadmap ended with a limited Git
smart-HTTP clone. After M25 it was dropped: reaching the real Internet
(M26) and public HTTPS (M27) come first, and what follows them is not
planned yet. The Git plan, split into an offline object library and the
clone, is in `git show aea4e76:docs/BUILD_SPEC.md`.

### Scope guardrail

The table is a horizon, not a commitment to implement M7–M27 unchanged. After
every accepted milestone, rewrite the remaining plan around the evidence. In
particular, split any milestone whose implementation cannot remain reviewable
and independently testable.
