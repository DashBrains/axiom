# Axiom status

## Current milestone
M25 — TLS, certificate validation, and HTTPS: complete. Everything below passed on the final code, on macOS and in the Ubuntu 24.04 container, with the same boot archive.

## Verified
- **Prerequisites** (on `91a71c3`): `docs/status.md` recorded M24 complete (commit `f63d5d8`): `time` and `random` fail explicitly (ADR 0028), and `fetch` and `http-client` (M23) work over plaintext. The post-M24 revision asked for a dependency review in an ADR before any code, with a stop condition.
- **The dependency review** ([ADR 0029](adr/0029-tls-dependency-review-and-https.md)), written before any repository code, from candidates built for `x86_64-unknown-none` with the pinned toolchain in a scratch crate outside the repository:
  - **`rustls` with `ring` or `aws-lc-rs` rejected:** their C and assembly would make the boot archive host-dependent.
  - **`rustls-rustcrypto` rejected:** alpha and unaudited.
  - **`embedded-tls`'s own verifiers rejected:**
    - `rustpki` lacks basicConstraints checks and calls `unwrap()` on server data;
    - `webpki` pins `rustls-webpki` 0.101.7 with `ring`, which RUSTSEC-2026-0098 affects.
  - **Chosen:** `embedded-tls` 0.19.0 (TLS 1.3, `no_std`, no allocator), with certificates checked by `rustls-webpki` 0.103.15 (audited by Cure53 in 2020, past every 2026 advisory) through our verifier, and RustCrypto primitives (`aes-gcm` reviewed by NCC Group in 2020).
  - The stop condition did not apply: the review justified the constants below by measurement.
  - **What a connection is:**

    | | Supported |
    |---|---|
    | Protocol | TLS 1.3 |
    | Cipher suite | `TLS_AES_128_GCM_SHA256` |
    | Key exchange | `secp256r1` |
    | Signatures (handshake and certificates) | `ecdsa_secp256r1_sha256` |
    | SNI | sent for names, not addresses |
    | Not supported | PSK, 0-RTT, client certificates, ALPN, RSA |
- **Acceptance — `tools/test-serial.sh https`:** pass, two boots (33 each), with the NIC, `netpeer`'s TLS server, a fresh writable volume holding `/disk/etc/anchors`, and the clock pinned to 2024-02-29.
  - **Boot 1, with RDRAND, 12 checks:**
    - `fetch` over TLS 1.3: `/small.txt` printed; `/big.bin` (20,000 bytes, many records) saved and read back exactly, with no `.part`; `https://10.0.2.2/…` by address; port 4438 through an intermediate CA; `/close.txt` ended by `close_notify`;
    - refused, each with its reason printed:

      | Port | `fetch` prints |
      |---|---|
      | 4431 | `the certificate is for another name` |
      | 4432 | `the certificate has expired` |
      | 4433 | `the certificate is not valid yet` |
      | 4434 | `the certificate's issuer is not trusted` |
      | 4435 | `the certificate's signature is invalid` |
      | 4436 | `the certificate was issued by a non-CA` (a leaf acting as a CA) |
      | 4437 | `the TLS handshake failed (InvalidCipherSuite)` (the TLS 1.2 ServerHello) |
    - a refused save leaves neither the file nor its `.part`;
    - without `close_notify` (port 4439), a close-delimited body is refused (`the connection closed without close_notify`), and a framed body completes;
    - fail-closed: with the clock hidden, HTTPS is refused (`no valid clock, so no HTTPS`) and HTTP still works; with `random` failing (10 injected failed attempts), HTTPS is refused (`the entropy source failed, so no HTTPS`);
    - every count is back at its baseline.
  - **Boot 2, `-cpu qemu64` (no RDRAND), 3 checks:** HTTPS is refused (`no entropy source, so no HTTPS`), HTTP works, counts at baseline.
  - **The peer's log:** seven `tls on P: handshake done (TLSv1_3, TLS13_AES_128_GCM_SHA256)`, each request (`https GET /big.bin on 443 -> 200 (20061 bytes)`, …), `tls downgrade: sent a TLS 1.2 ServerHello`, and nothing bad.
  - **The host's view:** `/https/big.bin 20000`, `/https/small.txt 19`, and `/etc/anchors 123`, on a clean, consistent volume.
- **Why the clock is hidden, not invalid:** QEMU's RTC cannot be made invalid. `-rtc base=1969-06-01` read back as 2069, because QEMU keeps century 20. The decoder's refusals are host-tested (M24); here a test-only switch (`wall_clock::HIDDEN`) makes `time` `Unavailable`.
- **`tools/test-serial.sh ping`** (interactive): pass (0). `fetch https://peer.axiom.test/small.txt` through `sh` prints the resource; the peer's log shows the HTTPS request.
- **Other cases:**
  - `http`'s unsupported-scheme example is now `ftp://`, since `https://` is supported;
  - `fs-negative` fills the larger RAM budget with as many files as it takes;
  - the rest are unchanged.
- **Found and fixed while implementing:**
  - **The stack:** the first HTTPS fetch overflowed the 16 KiB user stack into its guard page (a contained page fault). Measured: 20 KiB fails when verifying through an intermediate; 24 KiB passes every check. The stack is now 32 KiB, and the chain is bounded at the measured depth (the leaf and one intermediate).
  - **Hardware backends:** RustCrypto's AES, GHASH, and SHA-2 choose SIMD at run time, which needs SSE that ring 3 lacks, and LLVM crashed compiling two of them for this target. They are forced to portable backends; `fetch` has no SIMD instruction.
  - **Keys:** OpenSSL wrote the keys as SEC1; they are now PKCS#8, which `rustls` takes.
  - **Anchors only where HTTPS runs:** the first full CI put `/disk/etc/anchors` on every test volume. That broke the exact cluster arithmetic of the nearly-full volume (`edit`, `fat-write`) and the fixture's listings (`fat`, `disk`). Volumes now get anchors only through a `fat-tls` disk kind (`https`, `ping`, `run-qemu.sh`), and the fixture is unchanged.
  - **The archive differed between hosts** (ADR 0029). The container's archive differed from macOS's in `fetch` and then `edit`:
    - **Registry paths** in `fetch`'s panic locations named the builder's cargo home. `tools/build-image.sh` remaps it to `/cargo`. Cargo's `trim-paths` fixed `fetch`'s strings, but swapped two functions in `edit` on Linux only, as M23 had seen; it was dropped.
    - **Crate metadata:** `fetch` still differed in code (`.text` by 192 bytes). Cargo hashes the host triple into build scripts' metadata, and from there into every crate above one, including every program. Mac and Linux had different hashes for `heapless`, `generic-array`, every program, and the RustCrypto crates, and the same for crates without a build script below them (`typenum`, `bitflags`, `rustls-webpki`). rustc orders generic instances by symbol name, so the code differed. `tools/rustc-stable-metadata.sh` (the script's `RUSTC_WRAPPER`) replaces the metadata of target crates with a hash of host-independent inputs.
    - **Ruled out on the Mac:** another checkout path, and a toolchain cloned to another path, both built byte-identical programs; rebuilding was deterministic.
    - **Checked:** after both changes, `tools/build-image.sh --release` in an Ubuntu 24.04 container and on macOS gave the same 21 programs byte for byte and the same archive, `2b8c4b1a…d006`. No program contains a host path. The final runs below (after the TCP fix changed `netd`) agree again, on `5215fd7d…4c66`.
  - **A held port:** an interactive `run-qemu.sh --net` session held the test network's ports. It was closed by its owner before the network cases ran.
  - **A stalled HTTPS download** (found by the smoke test, in M22's code; ADR 0026 amended):
    - **Symptom:** `fetch https://…/big.bin` sometimes printed `timed out` (2 of about 30 interactive fetches; never in a test case).
    - **Cause:** in both failures, the guest's ARP entry for the peer expired (60 s after it was learned) while the transfer's window was closed. The window update that reopened it found no entry, so `netd` dropped it, and nothing sent it again: an ACK has no retransmission timer, and `netpeer` never probed a zero window. The peer's log ends `tcp window 0 from guest`, then the guest's ARP request, then its reset 5 s later. Test cases finish within 60 s of boot, so they never meet an expiry.
    - **Reproduced** with a temporary 15-tick expiry and neither fix: 3 of 4 HTTPS downloads timed out, with the same log. A 6-tick expiry broke even the handshake (each retransmission finds the entry expired again), so it says nothing about the fix.
    - **Fixed on both sides:** `netd` tells TCP when a segment did not go out (`Connection::not_sent`), and the ACK is due again; `netpeer` probes a closed guest window every second (RFC 9293 3.8.6.1). With the guest fix, alone or with the probe, the 15-tick runs saved 4 of 4. The probe alone cannot recover there (its answers meet an expired entry too), so its recovery is checked by a host test instead. The temporary changes were reverted and checked against copies taken before.
- `cargo test --workspace --exclude kernel` — pass, 349 host tests (335 before):
  - `tls-client` 6 (new):
    - the committed anchors;
    - valid chains by name, by address, and through an intermediate, at the pinned date and today;
    - every bad certificate, by reason, and the window's edges;
    - a raw public key and a mismatched SNI;
    - `CertificateVerify` against the transcript, with a damaged signature and another scheme;
    - the anchors format;
  - `netpeer` 25 (6 new): the guest's own client against the TLS server on every port, in memory (fetches, refusals by reason, the downgrade, a cut stream), the anchors file, the downgrade's bytes; a lost window update recovered by the probe;
  - `net-stack` 45 (1 new): a window update that never left is due again, and an empty probe below the window is answered with the window;
  - `mkfatdisk` 6 (1 new): an extra file in a new directory;
  - `http-client`: `https://` URLs and the `Host` port, in existing tests.
- **Mutation checks** (run alone, each applied by script, which asserts that its replacement matched, then reverted; a hang counts as caught, since the whole process group is killed after 300 s, or 600 s for QEMU). Each was caught:
  - **`tls-client`:** validity time ignored; the name not checked; `CertificateVerify` not checked; the transcript not signed; any signature scheme accepted; trailing bytes in the anchors.
  - **`fetch`** (each makes `https` fail): a cut body accepted; a fixed time without a clock; zeros without entropy.
  - **The TCP fix** (host tests): `not_sent` doing nothing (`net-stack`'s new test fails); `netpeer` never probing (its new test fails).
  - **Leftovers:** afterwards the tree was searched for every mutation's text; none was left.
  - **A false start:** `/tmp` had been cleared, which removed the mutation helper. The first run therefore did nothing; it was recreated and run again.
- **Final runs** (on the final code):
  - `cargo clean`, then `tools/ci.sh all` — exit 0: layout ok, fmt, metadata, 36 clippy runs (the workspace plus all 35 kernel test features), 349 host tests, the release image, and 39/39 QEMU cases (`https` new, two boots). Archive `5215fd7d1d788081119464ce0cf68040c7f47a715b15ca547ca1b6b132ff4c66`.
  - `tools/test-serial.sh --release` — 39/39; the same archive.
  - **Ubuntu 24.04 container** (QEMU 8.2.2), from a copy without `target/`: `tools/ci.sh all` exit 0 (36 clippy runs, 349 host tests, 39/39 QEMU cases), and `sha256sum target/initramfs.img` gave the same `5215fd7d…4c66`.
  - **One probe in the runs:** on both hosts, `netpeer` probed once in the `tcp` case, during its deliberate backpressure (the guest stops reading for 100 ticks); the case's checks are unaffected.
  - **Earlier, on the code before the TCP fix:** the same three runs passed (39/39 each, archive `2b8c4b1a…d006` on both hosts). One earlier macOS attempt hung at `sched`: QEMU printed nothing, and its watchdog's SIGTERM did not end it, so the run was stopped after 60 minutes. `sched` then passed 3 times alone, and the full run passed.
- **Interactive smoke test:**
  - **`tools/run-qemu.sh --net`** (the host's clock, not pinned, so the valid certificate is checked against today), driven through stdin:
    - boot prints `Axiom: clock: 2026-10-14 20:45:55 UTC (CMOS)` and `Axiom: entropy: RDRAND`, and starts `wcd` and `netd`;
    - `objects` shows `9/64 … 15 objects live`, and `mem` 1146 frames in use;
    - in `usermode sh`:
      - `date` printed `2026-10-14 20:46:21 UTC`;
      - `fetch https://peer.axiom.test/small.txt` and `fetch https://10.0.2.2/small.txt` printed `hello from netpeer`;
      - port 4432 was refused (`the certificate has expired`), and port 4434 too (`the certificate's issuer is not trusted`);
      - `fetch https://peer.axiom.test/big.bin disk/smoke.bin` saved 20000 bytes, and `ls disk` listed `smoke.bin`;
      - `fetch http://…` still works;
    - the peer's log shows three `handshake done (TLSv1_3, TLS13_AES_128_GCM_SHA256)`, and a reset from the guest on 4432 and 4434;
    - after `exit`, `objects` and the 1146 frames are unchanged; `reboot` rebooted.

    No panic. Nothing was left running. Frames in use rose from 625 in M24's smoke test, about what the larger heap (512 frames) and the services' larger stacks account for. That's arithmetic, not a measurement.
  - **Repeated downloads** (the stall's pattern): two sessions of six `fetch https://…/big.bin` 20 s apart saved 12 of 12; in each, the ARP entry expired during the fourth connection. Before the fix, one such session timed out on the fourth.
- **Reviewed against `docs/ARCHITECTURE.md`:**
  - **§3:** TLS runs in the user program. The kernel changed only constants (the stack, the program budget, the heap, and the RAM budget) and a test-only switch.
  - **§13:** the new code is in documented areas (`system/networking/tls`, `tools/netpeer/certs`); no layout change.
  - **§15:** certificate validation is delegated to an audited verifier; the threat model's limits are in ADR 0029.

## Changed
- `docs/adr/0029-tls-dependency-review-and-https.md` — new: the review and the decisions.
- `system/networking/tls/` — new: `tls-client`: the verifier on `rustls-webpki`, the P-256 adapter, the anchors format, the provider; tests.
- `system/utilities/fetch/` — `https://`: TLS preparation (clock, entropy pool, anchors), a stream over the connection channel, a transport-neutral exchange, refusals by reason.
- `system/networking/http/src/lib.rs`, `tests.rs` — `https://` URLs (`secure`, port 443), `UnsupportedScheme`.
- `tools/netpeer/src/tls.rs`, `tls/tests.rs` — new: the TLS server, one behavior per port, the anchors generator; tests.
- `tools/netpeer/certs/` — new: the committed test PKI (DER certificates, PKCS#8 keys), `make.sh`, and `anchors`.
- `tools/netpeer/src/tcp.rs`, `main.rs`, `http.rs`, `Cargo.toml` — TLS ports, `--write-anchors`, a `Host` with a port, `rustls` with `ring`; probes of a closed guest window (`persist`, `PERSIST_MS`), with a test.
- `system/networking/stack/src/tcp.rs`, `tcp/tests.rs`, `system/networking/netd/src/connections.rs` — `Connection::not_sent`: a segment that did not go out leaves an ACK due; `netd` reports it; a test.
- `docs/adr/0026-tcp-and-connection-channels.md` — amended: the lost window update and both fixes.
- `protocols/kernel-abi/src/lib.rs` — `STACK_PAGES` 4 → 8, `MAX_PROGRAM_PAGES` 48 → 96.
- `kernel/src/memory/heap.rs`, `kernel/src/filesystem/mod.rs` — the heap 2 → 4 MiB, the RAM budget 1 → 2 MiB.
- `kernel/src/devices/wall_clock.rs` — the test-only `HIDDEN` switch.
- `kernel/src/tests/https.rs` — new: the `https` case.
- `kernel/src/tests/http.rs`, `fs_negative.rs`, `mod.rs`, `proxy.rs`, `kernel/Cargo.toml` — shared helpers, `ftp://`, the larger budget, `test-https`.
- `.cargo/config.toml` — `--cfg aes_force_soft --cfg polyval_force_soft` for the target.
- `tools/build-image.sh` — the cargo home remapped, and the metadata wrapper, for an archive identical across hosts.
- `tools/rustc-stable-metadata.sh` — new: the `RUSTC_WRAPPER` giving target crates host-independent `-C metadata`.
- `docs/adr/0014-initramfs-archive.md` — amended: the archive's remaining host dependence.
- `runtime/native/src/lib.rs`, `system/networking/netd/src/main.rs` — the 32 KiB stack in comments.
- `tools/mkfatdisk/src/main.rs` — a missing parent directory for an extra file; test.
- `tools/qemu-env.sh`, `tools/run-qemu.sh`, `tools/test-serial.sh` — the `fat-tls` disk kind; the `https` case; HTTPS in `ping`; `ftp://` in `http`.
- `Cargo.toml`, `Cargo.lock` — `tls-client`, and the reviewed dependencies.
- `docs/invariants.md` — N7.
- `README.md` — `fetch` with HTTPS, the peer's TLS ports, the `https` case, and the layout.
- `docs/status.md` — this ledger.

## Decisions
All recorded in [ADR 0029](adr/0029-tls-dependency-review-and-https.md):
- **The guest's TLS:** `embedded-tls` 0.19.0, with every certificate decision made by `rustls-webpki` 0.103.15 through our verifier, and RustCrypto primitives on portable backends. Everything is pure Rust, so the archive stays host-independent.
- **TLS 1.3 only,** with one suite, one group, and one signature algorithm.
- **Fail closed:** no HTTPS without a clock, random bytes, or anchors, and never a fallback to HTTP. A close-delimited body needs `close_notify`.
- **Trust anchors:** a versioned file (`AXTA` v1) at `/disk/etc/anchors`, holding only the repository's test CA, on the volumes HTTPS sessions use.
- **An archive identical across hosts:** the cargo home remapped, and host-independent crate metadata through a `RUSTC_WRAPPER`, both in `tools/build-image.sh`.
- **A window update is never lost for good** (ADR 0026 amended): the guest owes an ACK again when a segment did not go out, and `netpeer` probes a closed window every second, as RFC 9293 asks of senders.
- **Memory:** no allocator. The constants changed by measurement: a 32 KiB stack, 96-page programs, a 4 MiB heap, and a 2 MiB RAM budget.
- **The test peer:** `rustls` with `ring` in `netpeer`, on ports 443 and 4431–4439, with committed certificates made by `make.sh`.
- **Dependencies (reviewed):**
  - guest: `embedded-tls`, `rustls-webpki`, `rustls-pki-types`, `p256`, `sha2`, `rand_core`, `embedded-io`, and their RustCrypto dependencies;
  - host: `rustls` and `ring` for `netpeer`.

## Known limitations
- **Narrow TLS:** one suite, one group, and P-256 only. Most public servers would need RSA, P-384, or other suites.
- **`embedded-tls` is unaudited.** It ignores the ServerHello's version and suite fields (a mismatch fails in the key schedule), and has no HelloRetryRequest support.
- **Short chains:** at most one intermediate; a deeper chain is refused until its stack use is measured.
- **The trust anchor is a test CA whose key is public,** on a writable volume. Axiom trusts nothing real.
- **Larger memory for everyone:** every program gets a 32 KiB stack, and the heap and RAM budget doubled, for one program's needs.
- **One failure path is not exercised:** a `random` refill failing mid-handshake exits the program, but the pool covers the handshake, so this is untested.
- **The metadata wrapper is outside cargo's view.** Cargo does not fingerprint `RUSTC_WRAPPER`: artifacts from before it were removed by hand once, and the script's own rustflags keep its builds apart from others. A clash of crate name, version, and features within one program would fail the build. Only `tools/build-image.sh` uses it, so a plain `cargo build` of a program still has host-dependent bytes.
- **A missed window update waits for the next pass:** the ACK owed again goes out when `netd` next runs after the ARP reply, not from a queue; a probe from the peer costs the guest one `invalid` count. Only the window-update path was reproduced (with a 15-tick expiry); a real 60 s expiry was observed during a connection's handshake, not at a window update.
- **The QEMU watchdog only sends SIGTERM:** a QEMU that ignores it (seen once on macOS, at `sched`, before any output) hangs the run instead of failing the case.
- **GitHub CI:** hasn't run M25 yet (not pushed).

## Next milestone
M26 — reaching the Internet: routing and QEMU's user networking, as specified in `docs/BUILD_SPEC.md`; not started.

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
