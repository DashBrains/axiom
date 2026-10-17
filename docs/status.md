# Axiom status

## Current milestone
M27 — HTTPS to public sites: complete. Everything below passed on the final code, on macOS and in the Ubuntu 24.04 container, with the same boot archive.

## Verified
- **Prerequisites** (on `ac07d59`): `docs/status.md` recorded M26 complete (commit `f0fad03`): the guest reaches the Internet through QEMU's user networking and `fetch http://` works against public sites, while every public HTTPS site was refused: too many certificates for `MAX_CHAIN` (2), ECDSA P-256 only, and only the test CA trusted. The plan asked for a review in an ADR before any code.
- **The review** ([ADR 0031](adr/0031-https-to-public-sites.md)), written before any repository code, from evidence gathered on the host on 2026-10-16 (the measurements after the code, on 2026-10-17):
  - **Handshakes:** `openssl s_client`, offering only the guest's suite and group (TLS 1.3, `TLS_AES_128_GCM_SHA256`, `secp256r1` with its key share), against 35 popular sites. All 35 completed it with RSA-PSS offered too; with ECDSA only, 18 failed (www.rust-lang.org, crates.io, docs.rs, www.python.org, www.kernel.org, www.debian.org, …). So no other suite or group was needed (RFC 8446 §9.1 makes both mandatory), no HelloRetryRequest can happen (the guest offers one group and sends its share), and RSA is needed.
  - **Chains:** `rustls-webpki` built each site's path against Mozilla's store (`webpki-roots` 1.0.9) in a scratch crate: 2–4 certificates sent (up to 7,079 bytes), 1–2 intermediates used, unused cross-signed roots, certificates signed with ECDSA P-256 or P-384 (SHA-256 or SHA-384) and RSA PKCS#1 v1.5 (SHA-256 or SHA-384), RSA keys of 2,048, 3,072, and 4,096 bits; every ECDSA chain needs P-384.
  - **Options measured** in a scratch build for the target: `p384` adds about 88 KB of code; RSA through the RustCrypto `rsa` crate about 73 KB plus a heap; RSA on `crypto-bigint` (already in the tree) about 10 KB. None has SIMD.
  - **Advisories:** none in the RustSec database (2026-10-16) for `p384`, `crypto-bigint`, `ecdsa`, `elliptic-curve`, or `webpki-roots`.
  - **Chosen:** Mozilla's store via `webpki-roots` 1.0.9 in an `AXTA` v2 anchors file (name constraints kept); `p384` 0.13.1; RSA verification on `crypto-bigint` 0.5.5 with RFC 8017's encoding checks written here (PKCS#1 v1.5 by comparing the whole expected encoding; PSS step by step with the salt as long as the hash); up to 5 certificates; the suite and group unchanged.

    | | Supported |
    |---|---|
    | Protocol | TLS 1.3 |
    | Cipher suite | `TLS_AES_128_GCM_SHA256` |
    | Key exchange | `secp256r1` |
    | Handshake signatures | `ecdsa_secp256r1_sha256`, `ecdsa_secp384r1_sha384`, `rsa_pss_rsae_sha256`, `_sha384`, `_sha512` |
    | Certificate signatures | ECDSA P-256 and P-384 with SHA-256 or SHA-384; RSA (2,048–4,096 bits) PKCS#1 v1.5 or PSS with SHA-256, SHA-384, or SHA-512 |
    | Trust anchors | Mozilla's store (`webpki-roots` 1.0.9, 121 roots) and the test roots (interactive sessions); the test roots alone (tests) |
    | Certificates per handshake | at most 5 |
    | Not supported | PSK, 0-RTT, client certificates, Ed25519 (advertised by `embedded-tls`, refused), TLS 1.2, HelloRetryRequest |
- **Acceptance — the `--internet` smoke test** (`tools/run-qemu.sh --internet`, macOS, QEMU 11.1, 2026-10-17, driven through stdin; not a CI check), `fetch https://… disk/out.txt` saved:

  | Site | What it covers |
  |---|---|
  | www.python.org (537 bytes) | RSA 2,048, one intermediate |
  | www.microsoft.com (9,126) | RSA 4,096 with SHA-384, two intermediates |
  | www.ebay.com (24,164) | RSA 3,072 with SHA-384, four certificates sent |
  | www.cnn.com (3,515) | a P-384 leaf and `ecdsa_secp384r1_sha384` |
  | letsencrypt.org (14) | a P-256 leaf signed with SHA-384, two P-384 intermediates |
  | example.com (577) | four sent, a cross-signed root unused |
  | crates.io (63), github.com (14,489), www.google.com (6,624) | RSA; P-256 under P-384 |

  www.rust-lang.org and www.wikipedia.org completed TLS and answered with redirects (reported). Refused cleanly: www.facebook.com (`InvalidCertificate`; see below) and four badssl.com hosts, which answer TLS 1.3 with a `handshake_failure` alert (TLS 1.2 only). `objects` was the same before `usermode sh` and after `exit`; `reboot` rebooted; no panic.
- **Found by the smoke test:** Meta's servers (www.facebook.com, www.instagram.com, www.whatsapp.com) split the Certificate message across two records (OpenSSL's trace: 1,017 and 1,972 bytes for a 2,945-byte message), and `embedded-tls` 0.19.0, the latest release, cannot reassemble it. Reproduced on the host by running the guest's own TLS code against the site, with `embedded-tls`'s log. Recorded as a limitation; `fetch` now says `the server's certificate message could not be parsed` instead of `InvalidCertificate`, since the verifier records a reason for every certificate it refuses itself.
- **The guest's TLS on the host:** the same `tls-client` code with the public store completed the handshake with 32 of the 35 measured sites (the 3 failures are Meta's).
- **Acceptance — `tools/test-serial.sh https`:** pass, two boots (33 each), with the NIC, `netpeer`'s TLS server, a fresh writable volume holding the test anchors (3 roots, 860 bytes), and the clock pinned to 2024-02-29.
  - **Boot 1, 14 checks (12 before):** everything M25 checked, and:
    - the new algorithms, served: an RSA chain (`rsa-valid` under `rsa-intermediate` under a 4,096-bit root; RSA-PSS in the handshake), 20,000 bytes saved over it and read back exactly; a P-384 chain; a deep chain of five certificates (a P-256 leaf signed with SHA-384 by a P-384 intermediate, under RSA 3,072 and 2,048 intermediates, plus an unused certificate);
    - refused by reason: the RSA leaf's and the P-384 leaf's bad signatures (`the certificate's signature is invalid`) and six certificates (`the server sent no certificate, or too many`).
  - **Boot 2, 3 checks:** unchanged.
  - **The peer's log:** ten `handshake done (TLSv1_3, TLS13_AES_128_GCM_SHA256)`, including ports 4440, 4442, and 4444, every request, and nothing bad.
  - **The host's view:** `/https/big.bin 20000`, `/https/rsa.bin 20000`, `/https/small.txt 19`, `/etc/anchors 860`, clean.
- **Memory, by measurement** (ADR 0031):
  - `fetch` takes 114 pages (80 of code, 34 of data and statics): over the 96 allowed, so `MAX_PROGRAM_PAGES` is 120. Not 128, so the largest program file stays under the RAM file system's 512 KiB per file, which `spawn`'s oversized-file check needs.
  - The stack: the `https` case failed at 40 and 44 KiB (contained page faults in the guard page, on the RSA port and the deep chain) and passed at 48 and 96 KiB; `STACK_PAGES` is 16 (64 KiB).
  - `fetch` has no SIMD instruction.
- **Other cases:** `ping` (HTTPS on the test volume), `fs-negative` (a larger `/bin`), `spawn` (the oversized file), and `user-negative` (the stack region) passed unchanged.
- **Found and fixed while implementing:**
  - **Test dependencies leaked into `fetch`'s build.** Checking our RSA against the `rsa` crate, and real chains against `webpki-roots`, from `tls-client`'s own tests broke the workspace build: cargo's per-package feature resolution (ADR 0001) built `fetch`'s crates with `std` and `getrandom`, then linked two variants of `rand_core`, `rustls-pki-types`, and `digest`. Those tests moved to `netpeer` (host-only), signing with `ring` (already there, under `rustls`) and applying raw private keys with `crypto-bigint`; `tls-client` re-exports the verifier's input types for them. `rsa` is not in the tree.
  - **OpenSSL rounds an RSA key of 2,049 bits down to 2,048.** The test key with a modulus of 8n + 1 bits (for PSS's shorter encoding) was made once with the `rsa` crate in a scratch crate and committed; `make.sh` keeps it.
- `cargo test --workspace --exclude kernel` — pass, 368 host tests (355 before):
  - `tls-client` 8 (2 new): the three test roots; the RSA, P-384, and deep chains and every damage (bad signatures, a missing link, six certificates, another name, expiry); P-384 handshake signatures; the v2 anchors format (constraints, bounds, version 1 refused);
  - `netpeer` 40 (11 new): the guest's client against ports 4440–4445 (RSA with RSA-PSS, P-384, the deep chain served; bad signatures and six certificates refused by reason); the committed and public anchors files; seven public chains against Mozilla's store at their capture time (and refused with the test roots alone); RSA-PSS handshake signatures with each hash, PKCS#1 v1.5 there refused, mismatched schemes refused; and our RSA against `ring` (PKCS#1 v1.5 and PSS, every hash, 2,048/3,072/4,096-bit keys; any change refused; malformed PKCS#1 and PSS encodings; salts not the hash's length; `s + n`; strict keys; a 2,049-bit modulus).
- **Mutation checks** (run alone, each applied by script, which asserts that its replacement matched, then reverted; killed after 900 s). Each was caught:
  - **RSA** (`netpeer`'s tests): PKCS#1 v1.5's 0xff padding not checked; the digest not compared; PSS's final hash not compared; PSS's zero padding not checked; `s < n` not checked; an even modulus taken; an even or small exponent taken. The two PSS-padding and `s < n` mutations first survived: no test built such an encoding or signature. Tests that do were added, and both are now caught.
  - **The verifier** (`tls-client`'s and `netpeer`'s tests): PKCS#1 v1.5 taken in the handshake; the certificate count not checked; name constraints dropped from the anchors file; ECDSA's hash ignored (always SHA-256); a scheme mismatch reported as a bad signature.
  - **The `https` case** (QEMU): RSA PKCS#1 v1.5 accepting any signature on a non-empty message: the bad RSA signature port was accepted, and the case failed.
  - **Leftovers:** afterwards the tree was searched for every mutation's text and backup file; none was left.
- **A review by a subagent** (read-only, a smaller model, while CI ran; per the new `AGENTS.md` rule) of the docs against the code found six discrepancies (a stale doc link after a rename, ADR dates, the ADR's handshake table, the README on which volumes hold the public store, two headers); all were fixed. The comment fixes changed no code: the archive is the same.
- **Final runs** (on the final code):
  - `cargo clean`, then `tools/ci.sh all` — exit 0: layout ok, fmt, metadata, 37 clippy runs (the workspace, `qemu-test`, and all 35 test features), 368 host tests, the release image, and 40/40 QEMU cases. Archive `2e10cba9e65302942e228116fa17b4d5953cd46f2d61942148a1a1912cc50bff`.
  - `tools/test-serial.sh --release` — 40/40; the same archive.
  - **Ubuntu 24.04 container** (QEMU 8.2.2), from a copy without `target/`: `tools/ci.sh all` exit 0 (37 clippy runs, 368 host tests, 40/40 QEMU cases), and `sha256sum target/initramfs.img` gave the same `2e10cba9…0bff`. `https` and `ping` then passed 3 more times there.
- **Interactive smoke tests** (macOS, on the final code, driven through stdin):
  - **`tools/run-qemu.sh --net`** (the volume now holds Mozilla's store and the test roots): `fetch https://peer.axiom.test` on 443, 4440 (RSA), 4442 (P-384), and 4444 (the deep chain) printed `hello from netpeer`; 4441 was refused (`the certificate's signature is invalid`) and 4434 too (`the certificate's issuer is not trusted`, with the public store present); 20,000 bytes saved over RSA; the peer's log shows each handshake; `objects` the same before and after; `reboot` rebooted.
  - **`tools/run-qemu.sh --internet`:** the acceptance list above saved again on the final code; www.facebook.com printed `the server's certificate message could not be parsed`; `fetch http://example.com` still works.
- **Reviewed against `docs/ARCHITECTURE.md`:**
  - **§3:** TLS stays in the user program; the kernel changed only two shared constants (the stack and the program budget).
  - **§13:** the new code is in documented areas (`system/networking/tls`, `tools/netpeer`); no layout change.
  - **§15:** trust is Mozilla's store, pinned, on a writable volume; every certificate decision stays with an audited verifier; our RSA checks are recorded as unaudited (ADR 0031).

## Changed
- `docs/adr/0031-https-to-public-sites.md` — new: the review, the decisions, and the measurements.
- `docs/adr/0029-tls-dependency-review-and-https.md` — amended (status line).
- `system/networking/tls/src/lib.rs` — ECDSA P-256 and P-384 with SHA-256 or SHA-384, RSA PKCS#1 v1.5 and PSS (`ALGORITHMS`); handshake schemes by key; `MAX_CHAIN` 5; the `AXTA` v2 anchors file with name constraints (`MAX_ANCHORS` 160, 64 KiB); `config()`, what the guest offers (RSA added); re-exports for tests that drive the verifier.
- `system/networking/tls/src/rsa.rs` — new: RSA verification on `crypto-bigint` (strict `RSAPublicKey`, `s < n`, PKCS#1 v1.5 by whole-encoding comparison, PSS per RFC 8017 §9.1.2).
- `system/networking/tls/src/tests.rs`, `testdata/` — tests for the test roots, the RSA, P-384, and deep chains, P-384 handshake signatures, and the v2 format; seven public chains captured on 2026-10-17 (DER).
- `system/networking/tls/Cargo.toml`, `Cargo.lock` — `p384` 0.13.1 and `crypto-bigint` 0.5.5 (normal); `p384` with `pkcs8` (tests).
- `system/utilities/fetch/src/main.rs` — `tls_client::config`; an unparsable certificate message said plainly.
- `protocols/kernel-abi/src/lib.rs` — `STACK_PAGES` 8 → 16, `MAX_PROGRAM_PAGES` 96 → 120.
- `runtime/native/src/lib.rs`, `system/networking/netd/src/main.rs` — the 64 KiB stack in comments.
- `tools/netpeer/src/tls.rs`, `main.rs`, `tcp.rs`, `Cargo.toml` — ports 4440–4445 (RSA, P-384, their bad signatures, the deep chain, six certificates); anchors of the three test roots, and `--write-anchors FILE --public` with Mozilla's store (`webpki-roots` 1.0.9); `ring` and `crypto-bigint` for tests.
- `tools/netpeer/src/tls/rsa_tests.rs` — new: RSA against `ring`, hand-built malformed encodings signed with the raw private key, `s + n`, strict keys, a 2,049-bit modulus.
- `tools/netpeer/src/tls/tests.rs` — the guest's client against the new ports; public chains against Mozilla's store; RSA-PSS handshake signatures.
- `tools/netpeer/certs/` — `make.sh` makes only what is missing; new RSA, P-384, and deep-chain certificates and keys, `rsa-2049.key`, and the anchors (v2, three roots).
- `kernel/src/tests/https.rs`, `tools/test-serial.sh` — two new checks in boot 1, and their expectations.
- `tools/qemu-env.sh`, `tools/run-qemu.sh` — the `fat-web` disk kind (Mozilla's store and the test roots) for interactive sessions.
- `docs/invariants.md` — N7 (algorithms, chains of five, the public store).
- `README.md` — `fetch`, the peer's ports, `--internet` and the anchors, the `https` case.
- `docs/status.md` — this ledger.

## Decisions
All recorded in [ADR 0031](adr/0031-https-to-public-sites.md):
- **One suite and one group, unchanged:** all 35 measured sites accept them, and offering one group with its key share rules out HelloRetryRequest.
- **P-384 from `p384` 0.13.1, RSA on `crypto-bigint` with our encoding checks:** no heap in user programs, 60 KB smaller than the `rsa` crate; cross-checked against `ring` and real chains.
- **Mozilla's store through `webpki-roots` 1.0.9,** written to `/disk/etc/anchors` at disk build time (the interactive volumes), never compiled in; updated only deliberately. The tests keep the test roots alone.
- **Up to 5 certificates;** the path's depth is bounded by them, and the stack is measured at that depth.
- **Memory by measurement:** a 64 KiB user stack and 120-page programs (shared ABI constants, rule 9).
- **Independent RSA in tests lives in `netpeer`,** because `tls-client`'s own test dependencies leak features into `fetch`'s build under per-package feature resolution.
- **Dependencies (reviewed):** guest: `p384` 0.13.1, `crypto-bigint` 0.5.5 (already in the tree under `p256`); host: `webpki-roots` 1.0.9 (`netpeer`), `ring` 0.17.14 and `crypto-bigint` for `netpeer`'s tests.

## Known limitations
- **Handshake messages split across records are refused** (`embedded-tls` cannot reassemble them): www.facebook.com, www.instagram.com, www.whatsapp.com.
- **One suite and one group:** a server that needs others (none of the 35 measured) is refused; TLS 1.2-only servers (badssl.com) are refused.
- **Our RSA encoding checks are unaudited,** though cross-checked against `ring`, hand-built malformed encodings, and real chains.
- **No revocation, Certificate Transparency, or Mozilla's distrust-after dates;** the store changes only when `webpki-roots` is updated deliberately. The anchors file is on a writable volume.
- **Ed25519 is advertised** (by `embedded-tls`'s configuration, which cannot remove it) and refused.
- **Larger memory for every program:** a 64 KiB stack and 120 pages, for `fetch`'s needs.
- **The smoke test depends on the Internet and on remote sites,** so it is not repeatable as a check.
- **GitHub CI:** passed on `b4ad21d` (M27 and its revision), the first run since M25; the releases below ran the full checks again on GitHub.

## Next milestone
None is planned: the plan ends at M27 (0.5), and `docs/BUILD_SPEC.md` records the direction stated for what follows (a proper OS, starting with output beyond the serial console) without a milestone; not started.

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
- M27 — HTTPS to public sites: complete (commit `b29bf6b`); `BUILD_SPEC.md` then revised for M27 lessons. 0.5 is reached, and no milestone is planned after it: the direction stated after M26 (a proper OS, starting with output beyond the serial console) is recorded as a planning note, not a plan. The next plan inherits HTTPS that works with most public sites (32 of 35 measured), refusing split handshake messages (Meta's, an `embedded-tls` limit), TLS 1.2-only servers, and other suites or groups; Mozilla's store updated only deliberately, with no revocation; unaudited RSA encoding checks; a 64 KiB stack and 120 pages for every program; output on COM1 only, with the bootloader's framebuffer unused; GitHub CI not run since M25; and unchanged next numbers (syscall 30, error 21, kind 11, protocol operation 9, status 15). New notes on test dependencies reaching the target build, running the guest's library against real servers on the host, size probes the compiler cannot fold, mutations that need a hand-built bad case, OpenSSL's odd RSA sizes, fixtures with a capture time, and ABI limits that break a test's setup.
- Releases (after M27, not a milestone): v0.2.0, v0.3.0, and v0.4.0 published after the fact from `release/0.N` branches, each one release commit (version, `Cargo.lock`, the banner from the crate version, notes) on the commit that reached its horizon (`c8c4b76`, `875ac3a`, `08db02c`), each verified by CI on GitHub before its tag and by a local boot of its image; `main` merges the branches for their notes. v0.5.0 is released from `main`. v0.2.0's notes record M10's console-input defect (fixed in M11), which GitHub's runner did not hit.
