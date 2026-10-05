# Axiom status

## Current milestone
M23 — HTTP client and curl-like program: complete

## Verified
- **Prerequisites** (on `b9f5deb`): `docs/status.md` recorded M22 complete (commit `b499c62`), with `tcp` and `ping` passing on macOS and in the Ubuntu 24.04 container. `netd` carries TCP connections, each on a channel of its own (ADR 0026). The post-M22 revision chose `netpeer` for M23's HTTP server and asked for a host-tested, incremental parser in user space and saves through a temporary file and a rename.
- **Acceptance — `tools/test-serial.sh http`:** pass (33), 13 checks. `/bin/fetch` runs exactly as `usermode` runs it (both boot services running, so it gets the network service in slot 3), against `netpeer`'s HTTP server on port 80 of `10.0.2.2`, on a fresh writable FAT32 volume.
  - **Known resources:**
    - `/small.txt` (19 bytes) is printed (exit 0);
    - `/big.bin` (20,000 bytes, many segments; the peer's log shows the guest's window closing and reopening) is saved to `/disk/http/big.bin`, read back through the kernel's VFS equal to the pattern, and no `.part` remains;
    - `/chunked.txt` (four chunks, an extension, a trailer) is saved decoded, exactly 24 bytes;
    - `/close.txt` (no length) is printed to the close;
    - a URL by address, `http://10.0.2.2/small.txt`, saved over an existing `small.txt` (which first held `/close.txt`'s 27 bytes), replaces it with exactly the 19 bytes.
  - **Refusals** (each exits 1 with one `fetch: URL: why` line):
    - `404 Not Found`;
    - `301 Moved Permanently; redirect to http://peer.axiom.test/small.txt not followed`;
    - `response header too large` (a 5,000-byte header line);
    - `too many header lines` (40);
    - `conflicting body lengths`, for two different `Content-Length`s and for a length with chunked coding;
    - `invalid chunked framing`, saving to `bad.txt`: neither `bad.txt` nor `bad.txt.part` exists afterwards;
    - `connection closed before the end of the body` (a length of 1,000, then 10 bytes), saving over `small.txt`: it still holds its 19 bytes, and no `.part` remains;
    - `timed out` for the silent path, after at least 500 ticks;
    - `only http:// URLs are supported`, `not a valid URL` (port 99999), and `host not found`;
    - no arguments prints the usage and exits 2.
  - **Afterwards:** stopping both services, every count is back at its baseline.
  - **The peer's log** (checked by the harness): every request exactly as `fetch` sends it, by path and status (`http GET /big.bin -> 200 (20061 bytes)`, …, `http GET /silent -> no answer`), the `nxdomain` lookup, and nothing bad.
  - **The host's view of the volume:** `mkfatdisk --list` shows `/http/big.bin 20000`, `/http/chunked.txt 24`, and `/http/small.txt 19`, and `mkfatdisk --check` finds it consistent and clean, so every save was synced.
- **`tools/test-serial.sh ping`** (interactive): pass (0). Besides the M20–M22 steps, `fetch http://peer.axiom.test/small.txt` prints `hello from netpeer`, and the peer's log shows `http GET /small.txt -> 200 (77 bytes)`.
- **Other cases:** unchanged.
- `cargo test --workspace --exclude kernel` — pass, 325 host tests (315 before):
  - `http-client` 7 (new):
    - URLs, and the exact request;
    - every framing (length, chunked, close) split at every byte;
    - the head and its location;
    - 28 bad responses, each refused by its reason;
    - reset;
    - 30,000 damaged responses, which end without a panic;
  - `netpeer` 19 (3 new): every path through the guest's own parser; the guest's request accepted and others refused; and an HTTP exchange over the guest's own `tcp::Connection`.
- **Mutation checks** (run alone, each applied by script, which asserts that its replacement matched, then reverted; a hang counts as caught, since the whole process group is killed after 300 s). Each was caught:
  - **`http-client`** (by `bad_responses_are_refused_by_reason`):
    - two lengths taken;
    - a length with chunked coding taken;
    - header lines unbounded;
    - chunk sizes not checked;
    - a body cut short accepted;
    - excess data accepted.
  - **`netpeer`:** the `Host` header not checked (by `the_guests_request_is_accepted_and_others_refused`).
  - **`fetch`** (each makes `http` fail):
    - saving after a failure;
    - the `.part` file left behind;
    - no idle timeout;
    - a non-2xx response taken.
  - **The head limit:** raising it 4 times first showed a panic, in the parser's indexing, rather than a test failure. Accumulating now uses `get_mut`, so the 4 KiB buffer bounds the head even if the limit were wrong. After the change, raising the `limit` argument alone has no effect (the buffer still bounds the head), and raising the effective limit (`limit + 64`, which loosens the 64-byte chunk line) is caught. The other mutations ran before this change, on code it did not touch.
  - **Leftovers:** afterwards the tree was searched for every mutation's text; none was left.
- **The archive across hosts (found by the container run):**
  - **The cause:** `fetch` is the first program whose code keeps panic locations inside `core`. rustc stores those as `/rustc/<commit>/…`, then translates them to the local `rust-src`, so `fetch` named `/Users/…/.rustup/…` on macOS and `/root/.rustup/…` in the container.
  - **What was tried first:** Cargo's `trim-paths = "all"` fixed `fetch`, but changed `edit`'s code on Linux only (deterministic, and checked by building twice), so the archives still differed.
  - **The fix:** `.cargo/config.toml` passes `-Ztranslate-remapped-path-to-local-path=no` for `x86_64-unknown-none`. With it, all 20 programs were byte-identical on both hosts (checked program by program), and every program but `fetch` is unchanged. ADR 0014 is amended.
- **Final runs** (after both changes):
  - `cargo clean`, then `tools/ci.sh all` — exit 0: layout ok, fmt, metadata, 34 clippy runs (the workspace plus all 33 kernel test features), 325 host tests, the release image, and 37/37 QEMU cases (`http` new).
  - `tools/test-serial.sh --release` — 37/37.
  - **Ubuntu 24.04 container matching the CI runner** (QEMU 8.2.2, Ubuntu OVMF; a fresh copy without `target/`, run with nothing else editing the tree): `tools/ci.sh all` exit 0 — layout ok, 34 clippy runs, 325 host tests, 37/37 QEMU cases. Firmware frames appeared before the guest in 5 network logs, classified as such.
  - **Boot archive:** byte-identical on both hosts (20 programs): SHA-256 `66884ff5…a61091`.
- **Interactive smoke test:**
  - **`tools/run-qemu.sh --net`**, driven through stdin:
    - boot starts `wcd` and `netd`; `objects` shows `9/64 … 15 objects live`, and `mem` 625 frames in use;
    - in `usermode sh`:
      - `fetch http://peer.axiom.test/small.txt` prints `hello from netpeer`;
      - `fetch http://peer.axiom.test/big.bin /disk/big.bin` saves 20,000 bytes, and `stat` agrees;
      - `/chunked.txt` prints decoded;
      - `/redirect` is reported, not followed (exit 1);
      - `/short` saved over `/disk/big.bin` fails (exit 1), `stat` still shows 20,000 bytes, and `ls /disk` lists no `.part`;
      - `/silent` times out (exit 1); `https://example.com/` is refused; no arguments is usage (exit 2);
    - after `exit`, `objects` and the 625 frames are unchanged.

    No panic. The peer's log shows each request and nothing bad. Nothing was left running.
- **Reviewed against `docs/ARCHITECTURE.md`:**
  - **§3:** HTTP runs in a user program and a user-space library. The kernel and `netd` did not change; the kernel's only change is its test case.
  - **§6:** `fetch` uses the connection channels as they are; cancellation is closing the channel.
  - **§13:** the new code is in documented areas (`system/networking/http`, `system/utilities/fetch`); no layout change.

## Changed
- `system/networking/http/` — new: `http-client`, the URL parser, the request writer, and the incremental response parser; tests.
- `system/utilities/fetch/` — new program (`user-fetch`).
- `tools/netpeer/src/http.rs` — new: the HTTP server's paths and request check; tests.
- `tools/netpeer/src/tcp.rs`, `main.rs`, `Cargo.toml` — port 80 served by `http`; a test over the guest's TCP; `http-client` as a dev-dependency.
- `kernel/src/tests/http.rs` — new: the `http` case.
- `kernel/src/tests/mod.rs`, `tests/proxy.rs`, `kernel/Cargo.toml` — `test-http`.
- `tools/test-serial.sh` — the `http` case (NIC, writable volume, output, peer, and host checks); `fetch` in `ping`.
- `tools/build-image.sh` — ships `fetch`.
- `Cargo.toml`, `Cargo.lock` — `http-client` and `user-fetch`.
- `.cargo/config.toml` — `-Ztranslate-remapped-path-to-local-path=no` for `x86_64-unknown-none`.
- `docs/adr/0027-http-client-and-fetch.md` — new.
- `docs/adr/0014-initramfs-archive.md` — panic locations across hosts (amended).
- `docs/adr/0023-test-network-topology.md` — M23's server done.
- `docs/invariants.md` — N6 new.
- `README.md` — `fetch`, HTTP, the cases, and the layout.
- `docs/status.md` — this ledger.

## Decisions
All recorded in [ADR 0027](adr/0027-http-client-and-fetch.md), except the build flag (ADR 0014):
- **HTTP is a client's library, not the service's.** `http-client` is a `no_std` parser that takes data in pieces of any size, emits events, and never buffers the body.
  - Bounds: a 4 KiB head, 32 header lines, a 64-byte chunk line, and the caller's body limit.
  - The body's length has exactly one source; conflicts are refused.
  - Every error is final.
- **`fetch` is a client of the network service.** One GET per connection, with `Connection: close`. It reads until `CLOSE`, so excess data is caught.
  - Bounds: 5 s to connect, 5 s idle, and a 16 MiB body.
  - Non-2xx fails, and redirects are reported, not followed.
- **Saves are whole or absent:** a new `file.part` (`EXCLUSIVE`), renamed over `file` and synced only after a complete 2xx response; removed on failure.
- **`netpeer` serves HTTP on port 80,** one behavior per path, checking each request.
- **The archive stays identical across hosts:** `core`'s panic locations keep the toolchain's `/rustc/<commit>` form.
- **Dependencies:** no external crates. New workspace crates: `http-client` and `user-fetch`.

## Known limitations
- **Plain HTTP only:** GET, one request per connection; no redirects, cookies, compression, authentication, proxies, or HTTP/2. `fetch` is not curl-compatible.
- **Throughput is low and unmeasured:** TCP's 4 KiB buffers, several copies per byte, and per-tick polling (ADR 0026).
- **A leftover `.part`:** a `file.part` left by a crash or reset makes saving to `file` fail until it is removed (`fetch` creates the `.part` with `EXCLUSIVE`). This path is not tested.
- **Free space:** `/disk`'s free space is checked only by the writes; by design a full volume fails the save and removes the `.part`, but this path is not tested.
- **No routing:** servers must be on the local network.
- **The build flag is unstable:** `-Ztranslate-remapped-path-to-local-path` is a nightly option of the pinned toolchain; a toolchain update must recheck the archive across hosts.
- **GitHub CI:** hasn't run M23 yet (not pushed).

## Next milestone
M24 — wall-clock time and entropy for user space, as specified in `docs/BUILD_SPEC.md`; not started.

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
