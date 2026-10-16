# Axiom status

## Current milestone
M26 — reaching the Internet: routing and QEMU's user networking: complete. Everything below passed on the final code, on macOS and in the Ubuntu 24.04 container, with the same boot archive.

## Verified
- **Prerequisites** (on `aea4e76`, with the post-M25 plan revision in the working tree): `docs/status.md` recorded M25 complete (commit `08db02c`); `fetch` downloads `http://` and `https://` resources from `netpeer`, and the guest reached nothing else. The NIC was wired only to `netpeer` (`tools/qemu-env.sh`), `net-stack` sent only on-link (`Config::on_link`, `NoRoute` otherwise), and DHCP's router was recorded but unused.
- **Routing** ([ADR 0030](adr/0030-routing-and-user-networking.md), invariant N8): `Config::next_hop` sends on-link destinations directly and any other unicast address to DHCP's router, which must itself be on-link. Our own address, the network's own and broadcast addresses, `0.0.0.0/8`, loopback, multicast, and reserved addresses have no route, and so has everything off-link without a router. `Stack::resolve` asks ARP for the next hop only. `netd` passes the lease's router to the stack and refuses an `OPEN` with no route; the programs print `no route`.
- **Acceptance — the `--internet` smoke test** (`tools/run-qemu.sh --internet`, macOS, QEMU 11.1, 2026-10-16, driven through stdin; not a CI check):
  - DHCP from QEMU's server: `net` showed `address 10.0.2.15/24 (DHCP Bound, lease 86400 s …)`, `router 10.0.2.2, DNS 10.0.2.3, DHCP server 10.0.2.2`;
  - `host example.com` printed `example.com has address 104.20.23.154 (ttl 50 s)`;
  - `ping 1.1.1.1 2` got 2 replies (`ttl 255`: slirp answers through the host's unprivileged ICMP socket, which macOS allows);
  - `fetch http://example.com` printed the page, and `fetch http://example.com disk/example.html` saved 577 bytes, listed by `ls disk`;
  - `fetch http://google.com` printed `301 Moved Permanently; redirect to http://www.google.com/ not followed`;
  - `fetch https://example.com` was refused cleanly (exit 1): `the server sent no certificate, or too many`. See the deviation below;
  - before `usermode sh` and after `exit`, `objects` showed the same `9/64 … 15 objects live`; `reboot` rebooted. No panic.
- **Deviation from the plan's acceptance:** it expected public HTTPS to be refused *for its unknown issuer*. Every site tried sends 3 or 4 certificates (`openssl s_client -showcerts` on the host agrees: www.google.com, github.com, and cloudflare.com 3; example.com, www.wikipedia.org, and letsencrypt.org 4), more than M25's bound of two (`MAX_CHAIN`). So `fetch` refuses them by the chain bound, before the issuer is checked. The refusal is clean and fails closed. Raising the bound needs the stack measured again, which is M27's scope, so nothing was changed.
- **What the real network showed** (the scope's "fix what is a defect"): nothing needed fixing.
  - DHCP against QEMU's server worked unchanged (a one-day lease; renewal at 12 h was not observed).
  - DNS through QEMU's forwarder: CNAME chains (`www.github.com`, `www.microsoft.com`), several names with single answers (`microsoft.com`, `amazon.com`, `apple.com`, `www.wikipedia.org`), `NXDOMAIN` (`does-not-exist.invalid`: `not found`), and a name with only IPv6 addresses (`ipv6.google.com`: `no IPv4 address`). No answer over 512 bytes or truncated was met.
  - `fetch http://neverssl.com` timed out; the host's own `curl` timed out on it in 2 of 3 tries (10 s each), so this is the site.
- **Acceptance — `tools/test-serial.sh route`:** pass, 15 checks, on the hermetic network: `netpeer` is the router, with a host behind it (`192.0.2.80`) that is also the lease's DNS server (`--dns`).
  - the lease names router `10.0.2.2` and DNS server `192.0.2.80`;
  - a ping to `192.0.2.80` is answered; ARP asked once, for the router only, and knows nothing else;
  - lookups (`far.axiom.test`, `peer.axiom.test`) go to the DNS server behind the router;
  - a TCP connection to `192.0.2.80:7` opens, 2,000 bytes come back exactly, and it closes cleanly;
  - an off-link address with nothing behind the router (`198.51.100.1`) times out, and still only the router is in the ARP cache;
  - a silent on-link host (`10.0.2.3`) is asked for, not routed: unreachable after 3 ARP requests;
  - our own address, `10.0.2.255`, `127.0.0.1`, and `224.0.0.1` have no route, and nothing was sent;
  - counts at baseline.

  The peer's log shows the far host's answers (`icmp echo request to 192.0.2.80 …`, `dns query … (at 192.0.2.80)`, `tcp syn to 192.0.2.80:7 …`, `tcp closed (port 7, 2000 bytes in, 2000 out)`), `router: nothing at 198.51.100.1, dropped`, ARP requests for `10.0.2.2` and `10.0.2.3` only, and nothing bad: every IPv4 frame went to the router's MAC, no ARP named an off-link address, and nothing on-link reached the router.
- **`tools/test-serial.sh ping`** (interactive): pass. New steps: `ping 192.0.2.80 1` is answered through the router, `ping 10.0.2.255` prints `ping: 10.0.2.255: no route` (it was `ping 10.0.3.1`, which now routes), and `fetch http://far.axiom.test/small.txt` prints `hello from netpeer`.
- **`netd`:** its "no route" check now pings `0.0.0.0`, `127.0.0.1`, our address, and `10.0.2.255` (it pinged `10.0.3.1` and `8.8.8.8`, which now go to the router); still 29 checks.
- `cargo test --workspace --exclude kernel` — pass, 355 host tests (349 before):
  - `net-stack` 47 (2 new): the next hop for on-link, off-link, and non-host addresses, with no router, a router off the network, and our own address as the router, and unconfigured; off-link ICMP, UDP, and TCP sent to the router's MAC with ARP asking only for the router, the far host's reply taken, an on-link host asked for itself, and nothing sent without a route;
  - `netpeer` 29 (4 new): the router reaching the far host and dropping the rest; misrouted frames reported (an on-link address sent to the router, another MAC on both the ICMP and TCP paths, ARP for an off-link address); the far host's DNS; HTTP from the far host over the guest's own TCP, and a refused port.
- **Mutation checks** (run alone, each applied by script, which asserts that its replacement matched, then reverted; killed after 600 s). Each was caught:
  - **`net-stack`** (host tests): off-link destinations sent directly; on-link destinations sent to the router; a router off the network accepted; loopback, `0/8`, and multicast routed; ARP asked for the destination instead of the next hop;
  - **`netpeer`** (host tests): the router-MAC check, the on-link-to-router check, and the off-link-ARP check each disabled;
  - **the `route` case** (QEMU): on-link destinations sent to the router (the peer logged `bad ipv4 from the guest: on-link 10.0.2.3 sent to the router`); `netd` not passing the router (every off-link check failed).
  - **Leftovers:** afterwards the tree was searched for every mutation's text and backup file; none was left.
- **Final runs** (on the final code):
  - `cargo clean`, then `tools/ci.sh all` — exit 0: layout ok, fmt, metadata, 37 clippy runs (the workspace, `qemu-test`, and all 35 test features), 355 host tests, the release image, and 40/40 QEMU cases (`route` new). Archive `6d520528b9282b75c20ee9ee6a620961eb8ab213c042657d1c1ef5e442258f62`.
  - `tools/test-serial.sh --release` — 40/40; the same archive.
  - **Ubuntu 24.04 container** (QEMU 8.2.2), from a copy without `target/`: `tools/ci.sh all` exit 0 (37 clippy runs, 355 host tests, 40/40 QEMU cases), and `sha256sum target/initramfs.img` gave the same `6d520528…8f62`. `route` and `ping` then passed 3 more times there.
  - **A false start:** the first macOS run stopped at clippy (`.clone()` of a `Copy` value in a new `netpeer` test); fixed, and every run above is after the fix.
- **Interactive smoke tests** (macOS, on the final code, driven through stdin):
  - **`tools/run-qemu.sh --net`:** `ping 10.0.2.2` and `ping 192.0.2.80` answered; `ping 10.0.2.255` printed `no route`; `host far.axiom.test`, `nc far.axiom.test 7 …` (echoed), `fetch http://far.axiom.test/small.txt`, and `fetch https://peer.axiom.test/small.txt` worked; `net` listed only the router in ARP; the peer's log has nothing bad; `objects` the same before and after; `reboot` rebooted.
  - **`tools/run-qemu.sh --internet`:** the acceptance session above, repeated on the final code with the same results.
- **Reviewed against `docs/ARCHITECTURE.md`:**
  - **§3:** routing is in the user-space service; the kernel did not change.
  - **§13:** the new code is in documented areas (`system/networking`, `tools/netpeer`, `kernel/src/tests`); no layout change.
  - **§15:** no new trust: the guest still accepts any frame for its address, and public HTTPS stays refused.

## Changed
- `docs/adr/0030-routing-and-user-networking.md` — new: one default route, `netpeer` as the router, and `run-qemu.sh --internet`.
- `docs/adr/0023`, `0024`, `0025`, `0026`, `0027` — amended where they said there is no routing.
- `system/networking/stack/src/lib.rs`, `tests.rs` — `Config::router`, `Interface`, `Config::next_hop` and `Stack::next_hop`; `resolve` resolves the next hop; `configure` takes the router; `Stack::on_link` removed (its one caller now asks for the next hop); tests.
- `system/networking/netd/src/main.rs`, `connections.rs` — the lease's router passed to the stack; `OPEN` refused by `next_hop`.
- `system/utilities/ping`, `nc`, `fetch` (`src/main.rs`) — `no route` wording; `ping` documents off-link hosts.
- `tools/netpeer/src/ip.rs`, `main.rs`, `services.rs`, `tcp.rs`, `http.rs` — the router: the far host `192.0.2.80` (ping, DNS, TCP and HTTP from its own address), checks of every frame's MAC, of ARP for off-link addresses, and of on-link packets sent to the router, `router: nothing at A, dropped`; `--dns`; `far.axiom.test`; tests.
- `kernel/src/tests/route.rs` — new: the `route` case.
- `kernel/src/tests/netd.rs`, `mod.rs`, `netclient.rs`, `proxy.rs`, `kernel/Cargo.toml` — `test-route`; `netd`'s no-route addresses.
- `tools/qemu-env.sh`, `tools/run-qemu.sh` — `prepare_internet_args`, `--internet`.
- `tools/test-serial.sh` — the `route` case and its peer's `--dns`; `ping`'s new steps.
- `docs/invariants.md` — N8.
- `README.md` — routing, `--internet`, the `route` case, `ping`'s description.
- `docs/status.md` — this ledger.

## Decisions
All recorded in [ADR 0030](adr/0030-routing-and-user-networking.md):
- **One default route,** from DHCP's lease, in `net-stack`; no routing table, redirects, or ICMP errors. ARP resolves next hops only.
- **No route** for non-host addresses, and for anything off-link without an on-link router.
- **The tests stay hermetic:** `netpeer` is the router, with one host behind it (TEST-NET-1), and checks that the guest routes.
- **The real Internet only interactively,** through QEMU's user networking (`--internet`, IPv6 off, nothing inbound); no check needs the Internet.
- **No new dependency,** and no change to the kernel, the ABI, or the service protocol (the next numbers stay syscall 30, error 21, kind 11, protocol operation 9, status 15).

## Known limitations
- **Public HTTPS is refused:** every site tried sends 3–4 certificates, over the bound of two, and only the test CA is trusted (M27).
- **No ICMP errors:** a router's "destination unreachable" is dropped as `Unsupported`, so a host nobody routes to times out rather than failing fast.
- **One default route,** no check that off-link packets come from the router's MAC.
- **Ping through `--internet` depends on the host:** QEMU forwards it through unprivileged ICMP sockets, which macOS allows and Linux allows only for groups in `net.ipv4.ping_group_range`. Only macOS was tried; replies show TTL 255, slirp's.
- **Not observed on the real network:** a DHCP renewal (QEMU leases for a day), and a DNS answer over 512 bytes or truncated. Each is handled as host-tested (ADR 0025), but not seen against a real server.
- **The smoke test depends on the Internet and on remote sites,** so it is not repeatable as a check (`neverssl.com` timed out from the host too).
- **The stack's other limits stay** (ADR 0024–0026): IPv4 only, no fragments, a 4 KiB TCP window without scaling, 2 connections, DNS over UDP only, 60 s ARP entries.
- **GitHub CI:** hasn't run M26 yet (not pushed).

## Next milestone
M27 — HTTPS to public sites, as specified in `docs/BUILD_SPEC.md`; not started.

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
- M25 — TLS, certificate validation, and HTTPS: complete (commit `08db02c`); `BUILD_SPEC.md` then revised for M25 lessons, and the old M26 split: M26 is now Git objects and packs, parsed and verified offline by a host-tested library (after a review of SHA-1, inflate, the memory plan, and the object database format), and M27 the clone over HTTPS onto the disk; 0.4 is reached, and the later horizon is M26–M27. M26 inherits no Git primitive in the tree, a 96-page program limit of which TLS takes about 53 pages of code, HTTPS session code inside `fetch`, a `GET`-only `http-client`, small measured downloads, and unchanged next numbers (syscall 30, error 21, kind 11, protocol operation 9, status 15). New notes on host-dependent crate metadata, run-time SIMD selection in RustCrypto, measuring a program's stack, a disk kind for extra test files, committed test keys, timers that tests never outlive, a QEMU that ignores SIGTERM, and checking free disk space. The plan was then revised again: Git is removed from it, M26 is now reaching the Internet (one default route through DHCP's router, `run-qemu.sh --internet` on QEMU's user networking, an off-link host behind `netpeer`'s router for the tests, and real-Internet checks only in the smoke test), and M27 HTTPS to public sites (a public root store, RSA and P-384, the suites real servers need); 0.5 is M26–M27, and nothing after M27 is planned yet.
- M26 — reaching the Internet: routing and QEMU's user networking: complete (commit `f0fad03`); `BUILD_SPEC.md` then revised for M26 lessons. M27 inherits the real Internet only interactively (`--internet`), and measurements of what public sites send: six sites completed a handshake with the guest's one suite, group, and signature algorithm (no HelloRetryRequest), but send 3–4 certificates (over `MAX_CHAIN`, and refused by that count before the issuer is checked); every chain needs ECDSA P-384 (the intermediates are signed by P-384 roots), the cross-signed roots they also send are signed with RSA, and the deepest path has two intermediates, deeper than M25's stack measurement. M27's review now separates how many certificates are accepted from how deep a path may be, and orders the checks so an unknown issuer is reported as such. Next numbers unchanged (syscall 30, error 21, kind 11, protocol operation 9, status 15). New notes on tests that asserted a missing capability, a peer playing several hosts, frame checks in the peer, measuring the real network before predicting it, and the Internet as smoke-only; the note on firmware frames before the guest corrected (seen on macOS too).
