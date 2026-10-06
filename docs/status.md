# Axiom status

## Current milestone
M24 — wall-clock time and entropy for user space: complete

## Verified
- **Prerequisites** (on `8131c3a`): `docs/status.md` recorded M23 complete (commit `08bbd77`), with `fetch` passing on macOS and in the Ubuntu 24.04 container. User programs had only `ticks`, and `netd` seeded its identifiers from the MAC address and the tick count. The post-M23 revision split the old M24 and asked for a strict, host-tested CMOS decoder, a reviewed entropy source chosen in an ADR, and explicit failures.
- **Acceptance — `tools/test-serial.sh clock`:** pass, two boots (33 each). Both run with the NIC and `netpeer`, and with QEMU's clock pinned to 2024-02-29 12:00:00 UTC (`-rtc base=…`, now used by every case).
  - **Boot 1, `-cpu qemu64,+rdrand`, 11 checks** from ring 3 through the syscall proxy:
    - the boot line `Axiom: clock: 2024-02-29 12:00:02 UTC (CMOS)`;
    - `time` equals the kernel's clock (within 1 s) and lies between the pinned time and 300 s after;
    - `time` advances 3 seconds over 300 ticks (4 allowed if a tick boundary falls between the reads);
    - a fresh CMOS reading agrees within 2 s: measured drift 0 s, on both hosts;
    - `random` fills 256 bytes, and two fills differ;
    - a length of 0 returns 0, and 257 is `InvalidArgument`;
    - unmapped, read-only (code), kernel, and partly mapped buffers are `InvalidArgument`, and the 8 mapped bytes of the partial buffer are unchanged;
    - 10 injected failed attempts make the call `Busy` with nothing written, and 9 are retried (the 10th fills the buffer);
    - `netd`'s `SEED` reply is `Entropy`;
    - every count is back at its baseline.
  - **Boot 2, `-cpu qemu64` (no RDRAND), 7 checks:**
    - `Axiom: entropy: none (no RDRAND)`;
    - the same three `time` checks;
    - `random` is `Unavailable` for lengths 0, 1, and 256, with nothing written, and 257 is still `InvalidArgument`;
    - `netd`'s `SEED` reply is `Predictable`;
    - every count is back at its baseline.
  - The peer's log shows each boot's DHCP exchange and nothing bad.
- **Acceptance — invalid RTC readings:** the `cmos-rtc` host tests refuse every impossible reading by reason. They also try every value of every register (each decoded exactly when it names a real time), and a simulated chip that is updating, changes midway, never settles, or never finishes updating.
- **`tools/test-serial.sh userland`** (interactive): pass (0). `date` prints `2024-02-29 12:00:04 UTC`, and `date now` prints the usage and exits 2.
- **`tools/test-serial.sh ping`** (interactive): pass (0). `net` shows `identifiers: from the kernel's entropy source`.
- **Other cases:** unchanged. Every boot now prints `Axiom: clock:` and `Axiom: entropy:` lines.
- `cargo test --workspace --exclude kernel` — pass, 335 host tests (325 before):
  - `cmos-rtc` 7 (new): BCD, binary, and 12-hour decoding; refusals by reason; every value of every register; the reading protocol against a simulated chip;
  - `abi` 22 (3 new): `Civil` against known Unix times (the epoch, leap days, 2038, 9999-12-31), every day from 1970 to 2200 both ways, and impossible dates; the new numbers;
  - `net-protocol`: `SEED` and `SeedReply`, in an existing test.
- **Mutation checks** (run alone, each applied by script, which asserts that its replacement matched, then reverted; a hang counts as caught, since the whole process group is killed after 300 s). Each was caught:
  - **`cmos-rtc`:** BCD digits not checked; PM ignored; readings not compared; updates ignored; the century not checked; binary mode ignored.
  - **`abi`:** no century leap-year rule; second 60 taken.
  - **The `clock` case:**
    - one more RDRAND attempt;
    - a failed fill copied out anyway. The first try at this mutation left the `?` in place, so it changed nothing and was not caught; the corrected one was caught;
    - length 0 answered without a source;
    - ticks not added to the boot reading;
    - `netd` never seeding from `random`;
    - `netd` reporting `Entropy` regardless.
  - **Not tested by a mutation:** raising `random`'s length bound alone changes nothing, because the 256-byte stack buffer refuses longer lengths anyway.
  - **Leftovers:** afterwards the tree was searched for every mutation's text; none was left.
- **Final runs:**
  - `cargo clean`, then `tools/ci.sh all` — exit 0: layout ok, fmt, metadata, 35 clippy runs (the workspace plus all 34 kernel test features), 335 host tests, the release image, and 38/38 QEMU cases (`clock` new, two boots).
  - `tools/test-serial.sh --release` — 38/38.
  - **Ubuntu 24.04 container matching the CI runner** (QEMU 8.2.2, Ubuntu OVMF; a fresh copy without `target/`, run with nothing else editing the tree): `tools/ci.sh all` exit 0 — layout ok, 35 clippy runs, 335 host tests, 38/38 QEMU cases. QEMU 8.2.2 accepts `+rdrand` under TCG; a feature TCG lacks draws a warning there, and this one draws none. Drift 0 s. No firmware frames appeared before the guest in this run.
  - **Boot archive:** byte-identical on both hosts (21 programs): SHA-256 `ed425d6b…fcead2`.
- **Interactive smoke test:**
  - **`tools/run-qemu.sh --net`** (the host's clock, not pinned), driven through stdin:
    - boot prints `Axiom: entropy: RDRAND` and starts `wcd` and `netd`;
    - `objects` shows `9/64 … 15 objects live`, and `mem` 625 frames in use;
    - in `usermode sh`:
      - `date` printed `2026-10-05 15:19:22 UTC`. The host showed 15:18:48 just before QEMU started; the script waits 25 s, then 3 s per line;
      - `date x` printed the usage;
      - `net` showed `identifiers: from the kernel's entropy source`;
      - `fetch` still works;
    - after `exit`, `objects` and the 625 frames are unchanged.

    No panic. Nothing was left running. The firmware's memory map now has 123 regions (105 in M23's smoke test). Frames in use are the same. A guess, not verified: OVMF allocates differently once the CPU has RDRAND.
- **Reviewed against `docs/ARCHITECTURE.md`:**
  - **§3:** the clock and the entropy source are privileged platform mechanisms. Policy stays out of the kernel: there is no pool, no mixing, and no fallback.
  - **Invariant 3:** port I/O and RDRAND are under `kernel/src/arch/x86_64/` (`cmos`, `rdrand`), behind two narrow modules.
  - **§13:** the new host-tested kernel library `kernel/cmos-rtc` was added to §13 and `tools/check-layout.sh` together. `date` is in `system/utilities`.

## Changed
- `kernel/cmos-rtc/` — new: the reading protocol and strict decoder; tests.
- `kernel/src/arch/x86_64/cmos.rs`, `rdrand.rs` — new: CMOS register access; RDRAND presence and one attempt.
- `kernel/src/arch/mod.rs`, `arch/x86_64/mod.rs` — export them.
- `kernel/src/devices/wall_clock.rs`, `entropy.rs` — new: the boot reading plus ticks; the bounded RDRAND source, with test-only injected failures.
- `kernel/src/devices/mod.rs` — reads the clock and looks for RDRAND at boot; prints both.
- `kernel/src/syscall/mod.rs` — `time` (28) and `random` (29).
- `protocols/kernel-abi/src/lib.rs` — `Unavailable` (20), `TIME`, `RANDOM`, `MAX_RANDOM`, the `time` module (`Civil`); tests.
- `runtime/native/src/lib.rs` — `time()` and `random()`.
- `system/utilities/date/` — new program (`user-date`).
- `protocols/network/src/lib.rs`, `tests.rs` — operation `SEED` (8), `SeedSource`, `SeedReply`.
- `system/networking/netd/src/main.rs` — seeds from `random`, or reports a predictable seed; answers `SEED`.
- `system/utilities/net/src/main.rs` — prints the identifiers' source.
- `system/utilities/edit/core/src/file.rs` — the new error in its message table.
- `kernel/src/tests/clock.rs` — new: the `clock` case.
- `kernel/src/tests/mod.rs`, `tests/proxy.rs`, `kernel/Cargo.toml` — `test-clock`; `cmos-rtc`.
- `tools/qemu-env.sh`, `tools/run-qemu.sh` — `-cpu qemu64,+rdrand`.
- `tools/test-serial.sh` — the pinned clock for every session; the `clock` case (two boots, the second without RDRAND); `date` in `userland`; the identifiers line in `ping`.
- `tools/build-image.sh` — ships `date`.
- `tools/check-layout.sh`, `docs/ARCHITECTURE.md` — `kernel/cmos-rtc` in §13.
- `Cargo.toml`, `Cargo.lock` — `cmos-rtc` and `user-date`.
- `docs/adr/0028-wall-clock-time-and-entropy.md` — new.
- `docs/invariants.md` — D7 and D8.
- `README.md` — the boot lines, `date`, `net`, the `clock` case, the pinned clock, and the layout.
- `docs/status.md` — this ledger.

## Decisions
All recorded in [ADR 0028](adr/0028-wall-clock-time-and-entropy.md):
- **Time is the CMOS clock read once at boot, plus ticks.**
  - The reading is bounded: two agreeing readings outside an update.
  - It is decoded strictly, with the century register required.
  - `time` (28) returns UTC Unix seconds or `Unavailable` (new error 20).
  - `abi::time::Civil` defines and converts the value.
- **Entropy is RDRAND,** chosen over a VirtIO RNG driver as the smaller mechanism that also exists on real hardware. It passes through with no pool, mixing, or fallback.
  - Each value gets 10 attempts, then `Busy`.
  - `random` (29) fills up to 256 bytes, all or nothing.
- **QEMU runs `-cpu qemu64,+rdrand`,** the default model plus RDRAND, and every test session pins the clock.
- **`netd` seeds from `random`,** and says so through a new, additive operation `SEED` (8).
- **Dependencies:** no external crates. New workspace crates: `cmos-rtc` (a kernel library) and `user-date`.

## Known limitations
- **The clock is read once.** It then drifts with the ticks (TCG's emulated time), and nothing sets or corrects it. A machine without a century register at 0x32 has no clock.
- **RDRAND is trusted as the CPU gives it.** A CPU without RDRAND has no source; a VirtIO RNG driver would be the next source.
- **RDRAND's own failure path is not exercised.** QEMU's RDRAND never fails, so only injected failures exercise the retry bound.
- **`netd`'s identifiers are seeded, not drawn from `random` each time.** Between seeds they come from non-cryptographic generators.
- **The protocol reports only the seed's source,** not its quality.
- **GitHub CI:** hasn't run M24 yet (not pushed).

## Next milestone
M25 — TLS, certificate validation, and HTTPS, as specified in `docs/BUILD_SPEC.md`; not started.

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
- M17 — channel IPC and a first user-space service: complete (commit `7add3af`); `BUILD_SPEC.md` then revised for M17 lessons and the network-stack decision: the VirtIO-net driver stays kernel-resident and the stack from Ethernet up runs as a user-space network service; a new M18 (waiting on several channels, endpoint transfer without leaking cycles, reaching a long-lived service, and a multi-client service) precedes it, so networking becomes M19–M24 and Git M25; M19 hands frames to the service through a handle, and M20–M22 build the stack as `system/networking` libraries and a service; new notes on testing blocking syscalls, exhausting the arena, adding object kinds, and duplicated checks in mutation tests
- M18 — waiting on several channels, endpoint transfer, and a multi-client service: complete (commit `fe1d04c`); `BUILD_SPEC.md` then revised for M18 lessons (M19 inherits `wait_any`'s readiness and wake contract for its frame handle, the 256-byte message limit that rules out frames over channels, boot services as the way to start the network service, the block driver's lessons, and the next ABI numbers, syscall 24 and error 20; M20 decides between a second services slot and a broker; new notes on testing counts in both directions, proving a path by making the other impossible, boot services in interactive images only, and relative timeouts)
- M19 — VirtIO network device, bounded packet buffers, and frames for a user-space service: complete (commit `aa71e47`); `BUILD_SPEC.md` then revised for M19 lessons (M20 inherits a kernel-held `NetDevice` handle that boot services cannot yet be granted, non-blocking frame syscalls with no wait for transmit room, a per-tick poll while waiting, a failed device that nothing re-initializes outside test kernels, `netpeer` speaking only the M19 test EtherType, a NIC attached to the `net` session only, and the next ABI numbers, syscall 27, error 20, and kind 11; M20 gains starting the service with the device grant, `netpeer`'s ARP and ICMP, and the harness's NIC for its cases; M21 and M22 use `netpeer`'s servers per ADR 0023; new notes on checking simulated devices against QEMU, testing pools whole, sentinel-free virtqueue chains, the test network, and the shell's `objects` line for new kinds)
- M20 — the network service: Ethernet, ARP, IPv4, and ICMP (`ping`): complete (commit `411a303`); `BUILD_SPEC.md` then revised for M20 lessons (M21 inherits `netd`, `net-stack`, and `net-protocol` version 1 to extend, a static address in a fixed stack configuration, no IPv4 broadcast or routing, the one-request-per-client model, 256-byte messages, full grant slots, `netpeer` rejecting UDP until it gains DHCP and DNS servers, and the next ABI numbers, syscall 28, error 20, and kind 11; M22 must choose a data path for byte streams; new notes on firmware frames before the guest, peer commands in the guest's traffic, testing a service from a test kernel, handle-transfer copies, and the boot-service table)
- M21 — UDP, DHCP, and DNS: complete (commit `a877b74`); `BUILD_SPEC.md` then revised for M21 lessons (M22 inherits protocol layers as host-tested state machines, an address from DHCP that can come and go, names from `RESOLVE`, no routing, a protocol that cannot carry a stream, `netd`'s state in a `Static`, `netpeer` rejecting TCP until it gains its endpoint, and the next numbers: syscall 28, error 20, kind 11, protocol operation 6, status 13; M22 decides the stream's data path in an ADR and adds a small client and `netpeer`'s TCP endpoint; new notes on state machines that return messages, malformed cases with exactly one defect, timers on a deadline, mutation runs alone, and long runs)
- M22 — TCP client: complete (commit `b499c62`); `BUILD_SPEC.md` then revised for M22 lessons, and the M23/M24 test servers decided: `netpeer` grows an HTTP server (M23) and a TLS server with repository-owned certificates (M24), ADR 0023 amended. M23 inherits the connection channel API (`OPEN`, `stream`, `nc` as the example), 2 connections and 4 KiB buffers, unmeasured low throughput, no routing, no heap in programs, and the next numbers (syscall 28, error 20, kind 11, protocol operation 8, status 15); M23's HTTP parser is a host-tested user-space library that parses incrementally, and saves go through a temporary file and a rename. New notes on the first endpoint a client sends being `Busy`, large service state as a constant static, channels without a "room again" wake, smoke tests with real programs, and killing a hung mutant's process group.
- M23 — HTTP client and curl-like program: complete (commit `08bbd77`); `BUILD_SPEC.md` then revised for M23 lessons, and the old M24 split: M24 is now wall-clock time and entropy for user space (the CMOS clock behind a `time` syscall, a reviewed hardware source behind `random`, `netd` seeded from it, `date`), M25 TLS and HTTPS on top of them, and M26 the Git clone; 0.4 now ends at M25. M24 inherits ticks as the only time, `netd`'s predictable seed (MAC and ticks, also used for TCP initial sequence numbers), no RDRAND under QEMU's default CPU, platform code under `arch` behind narrow interfaces, and the next numbers (syscall 28, error 20, kind 11, protocol operation 8, status 15). New notes on running a program as `usermode` does from a test kernel, archives that differ through `core`'s panic locations, mutations that panic, and saving downloaded data.
- M24 — wall-clock time and entropy for user space: complete (commit `f63d5d8`); `BUILD_SPEC.md` then revised for M24 lessons. M25 now begins with its dependency review (the guest's TLS library and cryptography, the user memory it needs, and `netpeer`'s TLS library and test certificates) in an ADR before any code, and stops and reports if nothing passes. Its acceptance adds refusing to connect without entropy or a valid clock, and an archive identical across hosts. M25 inherits `time` and `random` failing explicitly, the tests' pinned 2024-02-29 clock (which fixes the test certificates' windows), the 48-page program limit with `fetch` at about 11 pages, records reassembled from 255-byte messages, no external crate yet in a user program, and the next numbers (syscall 30, error 21, kind 11, protocol operation 9, status 15). New notes on the pinned clock, one image on two machines, injected failures for hardware QEMU never fails, mutations that change nothing, new error codes, toolchain details, and the firmware's memory map.
