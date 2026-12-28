> Historical status log through Axiom 0.5.3. See [status.md](../status.md) for current status.

# Axiom status

## Public repository (not a milestone)
Complete: this repository replaces a private one. The history is the same, with one change: the author's personal email address became a GitHub noreply address, so every commit has a new hash. The hashes cited in the documents were mapped to the new ones. The files of the last private commit and of its rewritten copy are identical. Releases 0.1.0 to 0.5.2 keep their tags and notes here, without images. CI runs on GitHub-hosted runners (`ubuntu-24.04`).

## 0.5.3 patch (not a milestone)
Complete: one service fix, and third-party notices with each release. No change to the ABI, syscall numbers, on-disk formats, or the message layouts of the wire and service protocols.

- **`netd` denial of service** (`04696a8`): a client could send a file, a directory, or a channel endpoint without `READ` with `CONNECT` or `OPEN`. `netd` kept it, every later `wait_any` failed, and the service exited. `netd` now polls the handle alone before keeping it. A bad `CONNECT` is closed, and a bad `OPEN` gets `BadRequest`. This is the defect 0.5.2 fixed in `wcd`; the review that found it had named both services, and 0.5.2 missed `netd`. The check is now `user_runtime::is_waitable`, used by both.
- **Third-party notices:** `tools/notices.sh` writes `THIRD-PARTY-NOTICES.txt` and `RUST-LIBRARY-NOTICES.html`, and the release workflow publishes them beside the image. CI runs the script too, so a license that `about.toml` does not accept fails before a tag. It also reads the bootloader's UEFI stage, which has its own lockfile and which `cargo deny check` does not see. That stage links one MPL-2.0 crate, `ucs2` 0.3.3. The script adds what cargo-about cannot find: the bootloader's MIT copyright line, the license of its embedded font (`docs/licenses/noto-sans-mono-OFL.txt`), and that of `compiler_builtins`. It fails on a crate without a license file that it does not know.
- **New tool:** cargo-about 0.9.3 (2026-10-26), from a checksum-pinned release in CI. It is from the authors of cargo-deny and is not a dependency of any crate.

### Changed
- `system/networking/netd/src/main.rs`, `connections.rs`, `system/utilities/wcd/src/main.rs`, `runtime/native/src/lib.rs`: the shared check and its two uses in `netd`.
- `protocols/network/src/lib.rs`: the module docs say how a bad handle is refused.
- `kernel/src/tests/netd.rs` (29 to 32 checks), `kernel/src/tests/tcp.rs` (20 to 22), `tools/test-serial.sh`.
- `about.toml`, `tools/notices.sh`, `docs/licenses/` (new), `SECURITY.md`, `tools/ci.sh`, `tools/check-layout.sh`, `.github/workflows/`, `docs/ARCHITECTURE.md` §13, `CONTRIBUTING.md`.
- `Cargo.toml`, `Cargo.lock`: workspace version 0.5.3; `README.md`, `docs/BUILD_SPEC.md`, `docs/roadmap.md`, `docs/releases/v0.5.3.md` (new), this entry.

### Verified
On an Apple M2 Pro (macOS 27.2, QEMU 11.1):
- `tools/test-serial.sh netd tcp` with the new checks and the old `netd`: both fail, at "a directory sent to connect stops nothing" and "an OPEN with a directory is refused".
- With the fix, `tools/test-serial.sh netd tcp services` passes, and `tools/test-serial.sh --release` passes 41/41.
- Clippy with warnings denied for the `netd`, `tcp`, and `services` features, `cargo fmt --all --check`, `shellcheck tools/*.sh`, `tools/check-layout.sh`.
- `tools/notices.sh` under macOS bash 3.2, also with an empty cargo home: the same notices both times. It exits with 1 when a crate without a license file is not in its list.
- The rest of `tools/ci.sh` runs in GitHub CI on the pull request.
- **Not run:** the interactive smoke test and the Ubuntu 24.04 container check. GitHub CI covers Ubuntu 24.04.

### Known limitations
- One client can still stall `netd` or `wcd` (found in review, not reproduced). `receive` has no form that returns at once, so a client that keeps a copy of the end it gave away can take the message between `wait_any` and `receive`. A client can also connect both ends of one channel, and the service then answers its own refusals while `wait_any` returns the first ready entry. The fixes need a nonblocking `receive` and endpoint identity, which belong to the next ABI. `SECURITY.md` records both.
- `cargo deny` does not check the UEFI stage's lockfile, which `bootloader` 0.11.17 fixes. That stage links `xmas-elf` 0.8.0 (RUSTSEC-2025-0018, an out-of-bounds read in its hash-table API on a malformed ELF; the stage parses only Axiom's own kernel) and unmaintained or yanked crates.
- A network device handle passes the check. Receiving a message from it then fails, which drops only that client or connection.
- Nine entries in the notices are for crates that ship no license file. They show the standard license text with a placeholder for the copyright line.

## Licenses and public documents (not a milestone)
Complete: the repository has licenses and the documents a public repository needs. No change to the code, the ABI, on-disk formats, or protocols.

- **Licenses:** MPL-2.0 for every crate by default, MIT OR Apache-2.0 for `protocols/*` and `runtime/native`, and CC-BY-4.0 for the documentation. Contributions are signed off under the DCO. There is no contributor license agreement.
- **Dependencies:** `serde` 1.0.230 and `serde_json` 1.0.157, used only by the host tool `boot-image` through `bootloader`, replace versions that were yanked or had advisories (RUSTSEC-2026-0649, RUSTSEC-2026-0650, RUSTSEC-2026-0659).

### Changed
- `LICENSE`, `LICENSE-APACHE`, `LICENSE-MIT`, `docs/LICENSE` (new), the `license` field in every `Cargo.toml`, `README.md` (License section).
- `CONTRIBUTING.md`, `SECURITY.md`, `docs/roadmap.md` (new).
- `tools/check-layout.sh`, `docs/ARCHITECTURE.md` §13: the new top-level files, and a failure for a crate that declares no license.
- `docs/BUILD_SPEC.md`: points to `docs/roadmap.md` for what follows M27.

### Verified
- `tools/check-layout.sh` passes, and fails when one crate's `license` field is removed.
- `cargo metadata` reports a license for all 47 crates (44 MPL-2.0, 3 MIT OR Apache-2.0), and `cargo deny check licenses` passes.
- The full suite runs in GitHub CI on the pull request.

### Known limitations
- Source files carry no license header. The license is in each crate's manifest and in `README.md`.
- Release images did not yet include the notices of the third-party crates they link (added in 0.5.3).

## 0.5.2 patch (not a milestone)
Complete: one service fix and one recorded advisory, with no change to the ABI, syscall numbers, on-disk formats, or wire and service protocols. Released as 0.5.2 (below).

- **`wcd` denial of service** (`399acc4`): a client could send a file, or a channel endpoint without `READ`, as its CONNECT endpoint; `wcd` kept it, every later `wait_any` failed (`WrongKind`, or the missing right), and the service exited. `accept` now polls the endpoint alone before keeping it, and a client endpoint that cannot be received from (a network device passes the poll) disconnects only that client. Regression: the `services` case sends both bad endpoints and checks the service still serves (42 → 44 checks); without the fix the case hung until its 60 s timeout.
- **RUSTSEC-2026-0387** (`1c9f567`): `crypto-bigint` 0.5.5, under `tls-client`, has operations meant to be constant-time that can branch on secrets; only 0.7.6 and later are fixed. `embedded-tls` 0.19.0, the latest release, needs `p256` 0.13 and `ecdsa` 0.16, which need `crypto-bigint` 0.5, so no release reaches a fix. Approved by the user as a reasoned exception: `deny.toml` ignores it, and ADR 0031 records the exposure (the ephemeral P-256 key of each handshake). Replacing or upgrading the TLS stack is left for the roadmap.

### Changed
- `system/utilities/wcd/src/main.rs` — the endpoint check in `accept`, client receive errors disconnect the client, module docs.
- `kernel/src/tests/services.rs`, `tools/test-serial.sh` — the two new checks and the expected count (44).
- `deny.toml`, `docs/adr/0031-https-to-public-sites.md` — the advisory exception and its record.
- `Cargo.toml`, `Cargo.lock` — workspace version 0.5.2; `README.md` (test table and releases table), `docs/releases/v0.5.2.md` (new), this entry.

### Verified
On an Apple M2 Pro (macOS 27.2, QEMU 11.1, warm cache):
- `tools/ci.sh all` — exit 0 in 14 min 2 s: every check in `checks` (layout, fmt, shellcheck, metadata, `cargo deny` with advisories, bans, licenses, sources ok, clippy for the image and every QEMU case feature, host tests, release image), 442 host and Miri tests, 41/41 QEMU cases. Archive `7c0d589f627d9c7568c2a1d155b84591116bed3113e8e50ddbba33f67c4412e6`.
- `tools/test-serial.sh --release` — 41/41 in 4 min 34 s.
- `tools/test-serial.sh services` with the old `wcd` and the new test — fails (timeout), as expected.
- Smoke test (`tools/run-qemu.sh`, driven through stdin): banner `Axiom 0.5.2`, `help`, `usermode sh`, `wc disk/notes/todo.txt` through the boot service (`1 3 13`), `exit`, `objects`, `reboot`.
- **Not run:** the Ubuntu 24.04 container check. The Mac had 5.2 GB free and the check needs about 3 GB (a full disk crashed the machine twice before). GitHub CI covers Ubuntu 24.04 instead.
- **GitHub CI** passed on `d6b90f5`: checks 3 min 58 s, Miri 11 min 36 s, QEMU 7 min 7 s.

### Known limitations
- RUSTSEC-2026-0387 stays until the TLS stack moves past the RustCrypto 0.13 line.
- `wcd` cannot tell a channel from a network device before receiving; a network device is refused at its first receive, not at connect.

### Release
0.5.2 (`docs/releases/v0.5.2.md`, workspace version 0.5.2): approved and released from `main`. The tag `v0.5.2` is on the commit that records this; the release workflow runs `tools/ci.sh all` and `tools/test-serial.sh --release` again before it publishes the image.

## Cleanup (not a milestone)
Complete: a cleanup of the whole codebase after M27, with no new features and no change to the ABI, syscall numbers, on-disk formats, or wire and service protocols. Release 0.5.1 is prepared for approval (below).

- **Bugs fixed** (each a `fix:` commit, with a regression test wherever one can catch the bug; all mutation-checked, see Verified):
  - **TLS authentication bypass** (N7): `embedded-tls` 0.19.0 accepted `Finished` without `Certificate` and `CertificateVerify`, and `fetch` trusted the open connection. The verifier is now a state enum, and its callers refuse unless the server authenticated. Host tests in `tls-client` and `netpeer`. **Not done:** a QEMU-level test with a `netpeer` port that skips both messages (see Known limitations).
  - **Kernel:** `open` with CREATE/TRUNCATE mutated the volume before reserving its object and handle slots (V4); a refused mapping leaked its frame (F2); MMIO alignment was checked relative to the region, not the address; `switch_root` returned silently on a bad root (P7); the process constants shadowed the ABI's (R5); the disk's pin capacity was not tied to the object arena (V4).
  - **Drivers and parsers:** virtio-net's receive loop was unbounded under a concurrent device (D4, N2); the upper half of a 64-bit PCI BAR decoded as a BAR; an ELF segment in the last page overflowed.
  - **Network:** TCP's in-flight count underflowed after our FIN was acknowledged; a late ACK was checked against `snd_nxt`, not `snd_max`; a DHCP renewal could move the address under open connections; netd's port draw was unbounded.
  - **Tests:** `netpeer` was killed before logging its last frames; the clock case used the host clock (now QEMU's virtual clock); virtio-core's test page broke Stacked Borrows.
  - **Docs:** the heap size, the PIC, FAT32's write order and cross-link limit, RamFs, the PCI BAR docs, and the console's rule for untrusted text now match the code.
- **Security update** (approved during the work): `rustls-webpki` 0.103.15 → 0.103.16 (RUSTSEC-2026-0382) and `webpki-roots` 1.0.9 → 1.0.10 (RUSTSEC-2026-0381), both for the distrusted emSign intermediates. The public anchors file loses exactly the emSign ECC Root CA - G3 (124 anchors and 56,034 bytes before, 123 and 55,803 after). Recorded in ADR 0031.
- **Tooling:** `[workspace.lints]`, inherited by every crate; `clippy.toml` with `too-many-arguments-threshold = 3` and `max-fn-params-bools = 0`; `overflow-checks` in release; `cargo deny` (`deny.toml`), `shellcheck tools/*.sh`, and `tools/ci.sh miri` in `tools/ci.sh` and CI; `miri` in `rust-toolchain.toml`.
- **Code** (fixing causes, not sites): syscalls copy user memory only through `UserSlice<Read|Write>` (the 17 raw copy sites and the `write: bool` flag gone); typed `Object` accessors; one `close_quietly` in `runtime/native` and one `user_runtime::connect` (fetch, host, net, ping, nc, wc); one `Checks` helper for the QEMU cases; `Display` and `Error` on every cross-crate error; enums for HTTP framing and URL schemes, netd's clients and health, the DHCP client's phase, and TCP's FIN state (the header flags stay a bitmask with named constants); `From`/`TryFrom` or named helpers instead of narrowing casts; one page size (`abi::user::PAGE_SIZE`, with const asserts tying the VirtIO and ELF libraries' to it); `kernel_main`, `devices::init`, and the console shell's `run` as orchestrators; no `static mut`; one unsafe operation per block; milestone and ADR labels gone from comments.
- **Follow-up** (gaps a review of the cleanup found; tests, test tooling, CI, and docs only):
  - **netd's port draw** is now `net_stack::Stack::bind_ephemeral_tcp`, which takes the random source as a closure. It has host tests: draws that all collide give up after `PORT_ATTEMPTS`, and a free draw is bound. DNS's source ports use the same `ephemeral_port`, and the ports drawn are unchanged.
  - **`switch_root`'s panic** has a QEMU case, `bad-root` (41 cases now). Roots are plain `u64`s, so the callers keep P7, not a type. The safety contracts say a root that is not frame-aligned panics before CR3 is written, which makes the case's call sound.
  - **Dead code in test images:** `tools/ci.sh checks` adds one clippy run with every `test-*` feature plus `lint-all-cases`, which turns the crate-wide `expect(dead_code)` off. It found `Proxy::done`, which is removed. Details under Remaining suppressions.
  - **Miri runs every VirtIO test** (29 instead of 23). Under `cfg(miri)` the ring-wrap tests make 300 requests, and virtio-blk's simulated disk has 256 sectors. The simulated devices look up a DMA buffer's page once per buffer, not once per byte.
  - **The TLS bypass at the QEMU level** was not built (see Known limitations).
- **QEMU runner:** `tools/test-serial.sh` is driven by one `session_table`, prints `RESULT case=… result=… boots=… status=… seconds=…` per case, and takes `AXIOM_NET_PORT`. **A Rust runner in `tests/integration/` was built and compared, then not adopted:** identical checks, results, and QEMU command lines on all 40 cases, and the same speed (about 4 min 20 s each), but about 3,500 lines against 1,506, a hand-written regex engine (no regex crate), and it still needed the bash helpers in `tools/qemu-env.sh`. So the brief's "stop after step 1" applied; the bash runner stays.

### Changed
About 270 files over about 60 commits (`git log v0.5.0..`), each commit one logical change:
- `Cargo.toml`, `clippy.toml`, `deny.toml`, `rust-toolchain.toml`, `tools/ci.sh`, `.github/workflows/ci.yml` — the lint set, the three-parameter limit, release overflow checks, cargo-deny, shellcheck, and Miri.
- `kernel/` — the bug fixes above; `UserSlice` (`kernel/src/syscall/user_memory.rs`, new); typed objects, request structs, orchestrators, one unsafe operation per block; `kernel/src/arch/x86_64/port.rs` removed for the `x86_64` crate's `Port`; the QEMU test code (`kernel/src/tests/`) on one `Checks` helper.
- `kernel/<library>/`, `drivers/`, `protocols/`, `runtime/native`, `system/` — each crate cleaned to the lint set; the fixes in `pci`, `elf-check`, `virtio-net`, `net-stack`, `netd`, `http-client`, and `tls-client`; `Display` and `Error` on cross-crate errors.
- `tools/` — the image tools and `netpeer` cleaned (`netpeer`'s `wire.rs`, new); `tools/test-serial.sh` driven by `session_table` with `RESULT` lines; `AXIOM_NET_PORT` in `tools/qemu-env.sh` and `tools/run-qemu.sh`.
- `Cargo.lock`, `system/networking/tls/Cargo.toml`, `tools/netpeer/Cargo.toml` — `rustls-webpki` 0.103.16 and `webpki-roots` 1.0.10.
- Follow-up: `system/networking/stack/src/{lib,dns,tests}.rs` and `system/networking/netd/src/connections.rs` (the port draw); `kernel/Cargo.toml`, `kernel/src/arch/{mod.rs,x86_64/mod.rs,x86_64/paging.rs,x86_64/testing.rs}`, `kernel/src/tests/mod.rs`, and `tools/test-serial.sh` (`bad-root` and `lint-all-cases`); `kernel/src/main.rs` and `kernel/src/tests/proxy.rs` (the dead-code check); `drivers/{virtio/core,storage/virtio-blk,network/virtio-net}/src/tests.rs` and `tools/ci.sh` (Miri).
- `AGENTS.md` (the coding standards, rewritten first, and the measured command times), `README.md`, `docs/ARCHITECTURE.md`, `docs/BUILD_SPEC.md`, `docs/invariants.md`, `docs/adr/0031-https-to-public-sites.md` (amended), `docs/releases/v0.5.1.md` (new), and this ledger.

### Verified
- **Follow-up runs** (at `20d45db` and after, on an Apple M2 Pro with 12 cores and 32 GiB, macOS 27.2, QEMU 11.1, warm cache). The machine was not idle: macOS's storage services used about two cores throughout, and the load average was 6–11.
  - `tools/ci.sh checks` 25 s, `tools/ci.sh miri` 349 s, `tools/ci.sh qemu` 291 s (41 cases), and `tools/ci.sh all` 639 s, all exit 0. The `all` run made 39 clippy runs (the workspace, 37 `qemu-test`/`test-*` features, and `lint-all-cases`), ran 442 host and Miri tests, and passed 41/41 QEMU cases. Archive `5cef773f5225444da5a3cf95e0f04f6a6357303badc62b822529cf542aada9c2`, changed by netd's moved port draw.
  - `tools/test-serial.sh --release`: 41/41 in 267 s.
  - **Ubuntu 24.04 container**, from a copy without `target/` (QEMU 8.2.2, Ubuntu's OVMF, cargo-deny 0.20.2, cold): `tools/ci.sh all` exit 0 in 733 s (39 clippy runs, 442 host and Miri tests, 41/41 QEMU cases). `sha256sum target/initramfs.img` gave the same `5cef773f…a9c2`.
  - **Miri, before and after:** each skipped test timed alone under Miri, with a 900 s limit, before and after the change. The round trip's "after" includes the per-buffer DMA lookup; the other "after" figures were taken before it:

    | Test | Before | After |
    |---|---|---|
    | virtio-blk `initialization_negotiates_and_sizes_the_queue` | 141 s | 14 s |
    | virtio-blk `reads_writes_and_flushes_round_trip` | 251 s | 32 s |
    | virtio-blk `ranges_and_lengths_are_checked_before_the_device_sees_anything` | 135 s | 15 s |
    | virtio-blk `malformed_completions_reset_the_device_until_reinitialized` | 40 s | 38 s |
    | virtio-blk `ring_indices_wrap_around` | over 900 s (stopped) | 14 s |
    | virtio-core `indices_wrap_and_descriptors_recycle` | 182 s | 1 s |

    Only the two wrap tests drove tens of thousands of requests. `tools/ci.sh miri` took 275 s with the skips and takes 349 s without them. The "13 minutes" and "virtio-blk 672 s" reported in review match Miri's own `finished in` lines, which count its virtual clock, not wall time; virtio-blk's reads 966 s there now.
  - **Mutation checks of the new tests** (each applied by a script that asserted its match, then restored, with the tree searched afterwards): the port draw's bound removed fails `an_ephemeral_bind_gives_up_after_its_draws` (`Some(60000)` against `None`). `switch_root`'s panic made a return fails `bad-root`: the case panics instead with `switch_root returned from a root that is not a frame`. `Proxy::done` re-added fails the `lint-all-cases` clippy run and passes `--features kernel/test-ipc`.
- **Final runs of the cleanup** (before the follow-up, workspace version 0.5.1):
  - `cargo clean`, then `tools/ci.sh all` — exit 0 in 658 s: layout ok, fmt, shellcheck, metadata, `cargo deny check` (advisories, bans, licenses, sources ok), 37 clippy runs (the workspace and all 36 `qemu-test`/`test-*` features) with `too-many-arguments-threshold = 3`, 410 host tests, the release image, Miri (23 tests of the VirtIO drivers), and 40/40 QEMU cases. Archive `54791de2b1d373e75c5f2b7873cacdb970ca121d7eadf784c97563e3b462de30`.
  - Warm: `tools/ci.sh checks` 22 s, `tools/ci.sh miri` 277 s, `tools/ci.sh qemu` 250 s.
  - `tools/test-serial.sh --release` — 40/40 in 253 s.
  - **Ubuntu 24.04 container** (QEMU 8.2.2, Ubuntu's OVMF, cargo-deny 0.20.2), from a copy without `target/`: `tools/ci.sh all` exit 0 in 600 s (433 host and Miri tests, 40/40 QEMU cases), and `sha256sum target/initramfs.img` gave the same `54791de2…de30`.
- **Interactive smoke test** (`tools/run-qemu.sh --internet`, macOS, QEMU 11.1, driven through stdin): `help`, `objects`, `devices`, `usermode sh`; `ping 1.1.1.1` (3/3), `host example.com`; `fetch https://www.python.org disk/py.txt` (11,684 bytes) and `https://letsencrypt.org` (90,353 bytes) saved through the updated verifier, `https://github.com` refused cleanly (`response header too large`), `fetch http://example.com` printed the page; `exit`; `objects` the same as before; `reboot` rebooted.
  - **Found, not a regression:** `fetch https://www.cnn.com` (saved at M27) now never returns; the v0.5.0 image does the same, so the site's behavior changed. Not investigated further; `fetch` has no overall time limit while a server keeps the connection open.
- **Mutation checks** (one at a time on the final code, each applied by a script that asserted its match, then restored; the tree searched for leftovers afterwards, none):
  - **Caught** (13 fixes, 23 mutations): TCP in-flight (`fin_outstanding`); the PCI upper half (both the early return and the slot skip); `open`'s free-slot check and retired slots counted as free (arena and handle table); the frame freed after a refused kernel and user mapping; MMIO alignment on the offset; `KERNEL_PROCESS_RIGHTS` without ADMIN and `MAX_GRANTS` 3 (build); TLS: a skipped certificate treated as authenticated and the ordering check removed (`tls-client`); HTTP's reason and `Location` rules (three mutations); the ELF page end unchecked; `TCP_PORTS` below `MAX_CONNECTIONS` (build); the late ACK against `snd_nxt`, the `snd_nxt` catch-up, and the FIN test (three); the DHCP held-address guard (renewing and rebinding); `OBJECT_CAPACITY` 65 (build).
  - **virtio-net's receive bound:** re-posting inside the loop with a notification first hung the test; the simulator now fails the test past 100 batches, and the mutation fails in 0.01 s. Re-posting without a notification survives (the simulator acts only on notifications).
  - **No catching test at the time** (both have one now, see Follow-up runs): netd's port-draw bound (removing it was not run; netd had no host tests) and `switch_root`'s panic (made a silent return, `spawn` still passed: no caller produces a bad root). `netpeer`'s tests did not catch the TLS mutation (none skips the server's certificate); `tls-client`'s did.
  - **New compile-time checks:** the page-size asserts fail the build when the VirtIO or ELF page size is changed to 8192.
- **Every crate group was verified when it was cleaned:** its host tests, fmt, clippy (threshold 3), kernel clippy over every feature, and all 40 QEMU cases; the network groups also ran the nine network cases twice, with every `netpeer` log ending in `0 other`.

### Remaining suppressions
Every suppression is an `#[expect(…, reason = …)]`; there is no `#[allow]` (127 in all):

| Lint | Count | Where |
|---|---|---|
| `clippy::expect_used` | 31 | `kernel/src/tests` (a QEMU case fails by panicking) |
| `clippy::indexing_slicing` | 27 | `kernel/src/tests` 21, `drivers/network` 3, `system/networking` 2, `drivers/virtio` 1 |
| `clippy::too_many_arguments` | 27 | `kernel/src/syscall` 17 (handlers mirroring the syscall's registers), `kernel/src/tests` 9 (the typed syscall wrappers), `kernel/src/memory` 1 (`#[global_allocator]`'s generated `realloc`) |
| `clippy::let_underscore_must_use` | 13 | deliberate discards: kernel 7, drivers 2, `runtime/native`, `system/networking`, `system/shell`, `system/utilities` 1 each |
| `dead_code` | 9 | `kernel/src/scheduler` 4, `objects` 2, `arch` 1, `devices` 1, and one crate-wide in `kernel/src/main.rs` for single-case test images (a stated deviation, below) |
| `unsafe_code` | 6 | the crate roots of `kernel`, `drivers/virtio/core`, `drivers/storage/virtio-blk`, `drivers/network/virtio-net`, `runtime/native`, `system/utilities/crash` |
| `clippy::cast_possible_truncation` | 6 | constant conversions: `drivers/storage` 2, `kernel/src/memory` 2, `drivers/network` 1, `kernel/src/syscall` 1 |
| `clippy::large_enum_variant` | 3 | `kernel/src/process`, `system/networking`, `system/utilities` |
| `unconditional_recursion` | 1 | the double-fault test's deliberate stack overflow |
| `unreachable_code` | 1 | `run_selected_case` under `lint-all-cases`: with every case in one sequence, the fatal ones diverge |
| `clippy::mut_from_ref` | 1 | `runtime/native` |
| `clippy::large_stack_arrays` | 1 | `system/networking` |
| `clippy::wildcard_enum_match_arm` | 1 | `system/networking` |

**The crate-wide `dead_code` expect is a deviation from per-item suppressions.** Measured without it, one test image leaves 44 to 119 items unused, all `dead_code`: 119 for the fault cases and `qemu-test`, 44 for `spawn`, 46 for `input`, and 52 for `shell`. Keeping the shell reachable does not help, because the `shell` image itself leaves 52. Most of these items are test hooks in production modules (`spawn`, `wait`, `thread_slot`, scheduler counters, `filesystem::check`) that some cases use and others don't. Per-item suppressions would mean feature lists on about 60 items, and those lists would drift. The crate-wide expect stays for single-case images instead. `lint-all-cases` builds every case into one image with the expect off, so test code that no case uses fails clippy, and the normal image checks the rest.

The history-label sweep (`grep -rEn --include='*.rs' --include='*.sh' '^\s*(//|#).*(\bM[0-9]{1,2}\b|ADR [0-9]{4})' kernel system drivers runtime protocols tools`) finds one line: `kernel/src/process/services.rs:13`, "(ADR 0024)", kept because it names why there is no broker or naming service.

### Known limitations
- **No QEMU-level TLS bypass test:** the bypass is covered by host tests only. `tls-client` caught its mutation, but `netpeer`'s tests have no port that skips the server's certificate. `rustls` cannot serve one, because in TLS 1.3 it always sends `Certificate` and `CertificateVerify` unless the client resumes with a pre-shared key, and the guest offers none. It would take a purpose-built TLS 1.3 server in `netpeer`. That work was not done: the assistant's safety classifier stopped it during the cleanup and again in the follow-up.
- **virtio-net's simulator acts only on notifications,** so re-posting inside the receive loop without a notification would pass its tests; re-posting with one now fails them instead of hanging.
- **Commit `4bdb9a1`** also carries a readability rewrite of `tools/netpeer/src/main.rs` that its message does not mention.
- **Behavior changes, all deliberate and listed in their commits:** the TLS, HTTP, DHCP, and TCP fixes above; netd refuses an `OPEN` as `Busy` after 8 port draws; `nc` closes its handle on a malformed `OPEN` reply; `net` reports `InvalidArgument` for an oversized reply; boot-step panic messages name the invariant (`boot order (A1): …`); `netpeer` logs a failed TLS answer write it used to drop.
- **GitHub CI** passed on `9ef4337`, the first run of this work on GitHub: checks 3 min 21 s, Miri 7 min 2 s, QEMU 8 min 7 s. That commit also makes the release workflow install cargo-deny and ShellCheck, which `tools/ci.sh all` now needs, and raises its time limit to 90 minutes.

### Release
0.5.1 (`docs/releases/v0.5.1.md`, workspace version 0.5.1): approved and released from `main`. The tag `v0.5.1` is on the commit that records this; the release workflow runs `tools/ci.sh all` and `tools/test-serial.sh --release` again before it publishes the image.

## Current milestone
M27 — HTTPS to public sites: complete (the cleanup above came after it). Everything below passed on the final code, on macOS and in the Ubuntu 24.04 container, with the same boot archive.

## Verified
- **Prerequisites** (on `51ee382`): `docs/status.md` recorded M26 complete (commit `75538b2`): the guest reaches the Internet through QEMU's user networking and `fetch http://` works against public sites, while every public HTTPS site was refused: too many certificates for `MAX_CHAIN` (2), ECDSA P-256 only, and only the test CA trusted. The plan asked for a review in an ADR before any code.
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
- **GitHub CI:** passed on `93d9c7b` (M27 and its revision), the first run since M25; the releases below ran the full checks again on GitHub.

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
- M0 — reproducible project scaffold: complete (commit `ef14dd6`)
- M1 — serial boot proof: complete (commit `886d4ba`)
- M2 — exception and panic foundation: complete (commit `5cbae16`)
- M3 — memory foundation: complete (commit `138a5bd`); `BUILD_SPEC.md` then revised for M4–M7 (commit `c45d3d8`)
- M4 — timer and cooperative execution: complete (commit `c671ca9`); no post-M4 plan revision
- M5 — interactive serial shell: complete (commit `f4b44f3`); `BUILD_SPEC.md` then revised, splitting the old M7 into M7 and M8 (commit `09f94d9`)
- M6 — typed objects and handles: complete (commit `f5a736c`); Axiom 0.1 reached; `BUILD_SPEC.md` then revised for the post-0.1 horizon (M7, M8)
- After 0.1: CI and tag-driven releases added (`tools/ci.sh`, `.github/workflows/`, [ADR 0008](adr/0008-ci-and-releases.md)). `tools/ci.sh all` verified on macOS (checks) and in an Ubuntu 24.04 container matching the CI runner (all checks, and QEMU 8.2.2 with Ubuntu OVMF, 9/9 cases)
- `v0.1.0` tagged (annotated) on `c2a9d36` and pushed, which triggers the release workflow
- `BUILD_SPEC.md` replaced by the post-0.1 roadmap (M7–M23, release horizons 0.2–0.4), with the 0.1 plan archived at `docs/archive/BUILD_SPEC-0.1.0.md`
- M7 — ring 3 and validated syscall boundary: complete (commit `54c666b`); no post-M7 plan revision
- M8 — validated static ELF program: complete (commit `4a3d45e`); `BUILD_SPEC.md` then revised for M7–M8 lessons (M9, M10, M12 tightened)
- M9 — process and address-space objects: complete (commit `68059de`); `BUILD_SPEC.md` then revised (M10 rewritten around M9's single-running-thread model; M12 adds user `spawn`/`wait` syscalls)
- M10 — preemptive user scheduling and blocking waits: complete (commit `0b97f12`); no post-M10 plan revision; its console-input ownership defect fixed during M11
- M11 — VFS and writable RAM filesystem: complete (commit `9ac0b7b`); `BUILD_SPEC.md` then revised for M10–M11 lessons (M12 gains user `spawn`/`wait` details, program location choice, recovery-console handoff, and resource limits; M14 gains file-system identity, an I/O error code, and name limits; M13, M16, and M22 account for non-preemptible syscalls, console ownership, and the missing user heap)
- M12 — initramfs userland and user-space shell: complete (commit `cab037d`); `BUILD_SPEC.md` then revised for M12 lessons (M13 inherits the single-frame allocator, the frozen kernel half, and the one-disk runners; M14 weighs a mount point against a separate root handle for M12's tools; M15 decides flushing and builds on the `userland` harness; M16, M18, and M22 account for the program-size limit, raw console input, and handle passing)
- M13 — PCI, DMA, and VirtIO block device: complete (commit `276f478`); `BUILD_SPEC.md` then revised for M13 lessons (M14 inherits the polled block API, the `FS`/`BLOCK` lock order and latency, a per-run shared FAT image, and fixed-time image building; M15's multi-boot cases reuse one disk; M17 shares the VirtIO transport and needs multiple in-flight chains and a receive poller)
- M14 — read-only FAT32 data filesystem: complete (commit `021e55c`); `BUILD_SPEC.md` then revised for M14 lessons (M15 inherits a read-only-minded backend: caches, cursor, chain memo, and location ids to keep exact; open-file unlink semantics; writable per-case disks; two write gates; long names for new files; FAT copies and FSInfo; a nearly-full fixture for disk-full tests)
- M15 — writable FAT32 and persistence: complete (commit `e6a07fc`); `BUILD_SPEC.md` then revised for M15 lessons (M16 inherits a rename-based save that is `Busy` over an open file and has a crash window between its two steps, explicit `sync` for durability, distinct `NoSpace`/`Io`/`Unsupported` failures with deterministic triggers, and a multi-boot harness that needs a raw-keystroke step kind; M23 must reject trees FAT cannot represent; new notes on OVMF's `NvVars`, `fatfs` quirks, and stale copied build artifacts)
- M16 — user-space text editor: complete (commit `6ab4a09`); `BUILD_SPEC.md` then revised for M16 lessons and the IPC decision: a new M17 (channel IPC with handle transfer, proven by a user-space service) precedes networking, which becomes M18–M23 with Git at M24; 0.3 is reached and 0.4 now includes IPC; M17 inherits the reserved `Channel` kind, spawn-time delegation, the release-batch bound, fixed arena and handle-table sizes, the no-lost-wakeup rule, and the next ABI numbers (syscall 20, error 18); new notes on testing user programs from kernel code, `Region`, typed-ahead keys, raw-key harness steps, and `grep` under `pipefail`
- M17 — channel IPC and a first user-space service: complete (commit `bfa516b`); `BUILD_SPEC.md` then revised for M17 lessons and the network-stack decision: the VirtIO-net driver stays kernel-resident and the stack from Ethernet up runs as a user-space network service; a new M18 (waiting on several channels, endpoint transfer without leaking cycles, reaching a long-lived service, and a multi-client service) precedes it, so networking becomes M19–M24 and Git M25; M19 hands frames to the service through a handle, and M20–M22 build the stack as `system/networking` libraries and a service; new notes on testing blocking syscalls, exhausting the arena, adding object kinds, and duplicated checks in mutation tests
- M18 — waiting on several channels, endpoint transfer, and a multi-client service: complete (commit `7cd4baf`); `BUILD_SPEC.md` then revised for M18 lessons (M19 inherits `wait_any`'s readiness and wake contract for its frame handle, the 256-byte message limit that rules out frames over channels, boot services as the way to start the network service, the block driver's lessons, and the next ABI numbers, syscall 24 and error 20; M20 decides between a second services slot and a broker; new notes on testing counts in both directions, proving a path by making the other impossible, boot services in interactive images only, and relative timeouts)
- M19 — VirtIO network device, bounded packet buffers, and frames for a user-space service: complete (commit `3583232`); `BUILD_SPEC.md` then revised for M19 lessons (M20 inherits a kernel-held `NetDevice` handle that boot services cannot yet be granted, non-blocking frame syscalls with no wait for transmit room, a per-tick poll while waiting, a failed device that nothing re-initializes outside test kernels, `netpeer` speaking only the M19 test EtherType, a NIC attached to the `net` session only, and the next ABI numbers, syscall 27, error 20, and kind 11; M20 gains starting the service with the device grant, `netpeer`'s ARP and ICMP, and the harness's NIC for its cases; M21 and M22 use `netpeer`'s servers per ADR 0023; new notes on checking simulated devices against QEMU, testing pools whole, sentinel-free virtqueue chains, the test network, and the shell's `objects` line for new kinds)
- M20 — the network service: Ethernet, ARP, IPv4, and ICMP (`ping`): complete (commit `4d3e4b2`); `BUILD_SPEC.md` then revised for M20 lessons (M21 inherits `netd`, `net-stack`, and `net-protocol` version 1 to extend, a static address in a fixed stack configuration, no IPv4 broadcast or routing, the one-request-per-client model, 256-byte messages, full grant slots, `netpeer` rejecting UDP until it gains DHCP and DNS servers, and the next ABI numbers, syscall 28, error 20, and kind 11; M22 must choose a data path for byte streams; new notes on firmware frames before the guest, peer commands in the guest's traffic, testing a service from a test kernel, handle-transfer copies, and the boot-service table)
- M21 — UDP, DHCP, and DNS: complete (commit `444ce33`); `BUILD_SPEC.md` then revised for M21 lessons (M22 inherits protocol layers as host-tested state machines, an address from DHCP that can come and go, names from `RESOLVE`, no routing, a protocol that cannot carry a stream, `netd`'s state in a `Static`, `netpeer` rejecting TCP until it gains its endpoint, and the next numbers: syscall 28, error 20, kind 11, protocol operation 6, status 13; M22 decides the stream's data path in an ADR and adds a small client and `netpeer`'s TCP endpoint; new notes on state machines that return messages, malformed cases with exactly one defect, timers on a deadline, mutation runs alone, and long runs)
- M22 — TCP client: complete (commit `0e65e14`); `BUILD_SPEC.md` then revised for M22 lessons, and the M23/M24 test servers decided: `netpeer` grows an HTTP server (M23) and a TLS server with repository-owned certificates (M24), ADR 0023 amended. M23 inherits the connection channel API (`OPEN`, `stream`, `nc` as the example), 2 connections and 4 KiB buffers, unmeasured low throughput, no routing, no heap in programs, and the next numbers (syscall 28, error 20, kind 11, protocol operation 8, status 15); M23's HTTP parser is a host-tested user-space library that parses incrementally, and saves go through a temporary file and a rename. New notes on the first endpoint a client sends being `Busy`, large service state as a constant static, channels without a "room again" wake, smoke tests with real programs, and killing a hung mutant's process group.
- M23 — HTTP client and curl-like program: complete (commit `e17cc9a`); `BUILD_SPEC.md` then revised for M23 lessons, and the old M24 split: M24 is now wall-clock time and entropy for user space (the CMOS clock behind a `time` syscall, a reviewed hardware source behind `random`, `netd` seeded from it, `date`), M25 TLS and HTTPS on top of them, and M26 the Git clone; 0.4 now ends at M25. M24 inherits ticks as the only time, `netd`'s predictable seed (MAC and ticks, also used for TCP initial sequence numbers), no RDRAND under QEMU's default CPU, platform code under `arch` behind narrow interfaces, and the next numbers (syscall 28, error 20, kind 11, protocol operation 8, status 15). New notes on running a program as `usermode` does from a test kernel, archives that differ through `core`'s panic locations, mutations that panic, and saving downloaded data.
- M24 — wall-clock time and entropy for user space: complete (commit `cf57ece`); `BUILD_SPEC.md` then revised for M24 lessons. M25 now begins with its dependency review (the guest's TLS library and cryptography, the user memory it needs, and `netpeer`'s TLS library and test certificates) in an ADR before any code, and stops and reports if nothing passes. Its acceptance adds refusing to connect without entropy or a valid clock, and an archive identical across hosts. M25 inherits `time` and `random` failing explicitly, the tests' pinned 2024-02-29 clock (which fixes the test certificates' windows), the 48-page program limit with `fetch` at about 11 pages, records reassembled from 255-byte messages, no external crate yet in a user program, and the next numbers (syscall 30, error 21, kind 11, protocol operation 9, status 15). New notes on the pinned clock, one image on two machines, injected failures for hardware QEMU never fails, mutations that change nothing, new error codes, toolchain details, and the firmware's memory map.
- M25 — TLS, certificate validation, and HTTPS: complete (commit `d70116a`); `BUILD_SPEC.md` then revised for M25 lessons, and the old M26 split: M26 is now Git objects and packs, parsed and verified offline by a host-tested library (after a review of SHA-1, inflate, the memory plan, and the object database format), and M27 the clone over HTTPS onto the disk; 0.4 is reached, and the later horizon is M26–M27. M26 inherits no Git primitive in the tree, a 96-page program limit of which TLS takes about 53 pages of code, HTTPS session code inside `fetch`, a `GET`-only `http-client`, small measured downloads, and unchanged next numbers (syscall 30, error 21, kind 11, protocol operation 9, status 15). New notes on host-dependent crate metadata, run-time SIMD selection in RustCrypto, measuring a program's stack, a disk kind for extra test files, committed test keys, timers that tests never outlive, a QEMU that ignores SIGTERM, and checking free disk space. The plan was then revised again: Git is removed from it, M26 is now reaching the Internet (one default route through DHCP's router, `run-qemu.sh --internet` on QEMU's user networking, an off-link host behind `netpeer`'s router for the tests, and real-Internet checks only in the smoke test), and M27 HTTPS to public sites (a public root store, RSA and P-384, the suites real servers need); 0.5 is M26–M27, and nothing after M27 is planned yet.
- M26 — reaching the Internet: routing and QEMU's user networking: complete (commit `75538b2`); `BUILD_SPEC.md` then revised for M26 lessons. M27 inherits the real Internet only interactively (`--internet`), and measurements of what public sites send: six sites completed a handshake with the guest's one suite, group, and signature algorithm (no HelloRetryRequest), but send 3–4 certificates (over `MAX_CHAIN`, and refused by that count before the issuer is checked); every chain needs ECDSA P-384 (the intermediates are signed by P-384 roots), the cross-signed roots they also send are signed with RSA, and the deepest path has two intermediates, deeper than M25's stack measurement. M27's review now separates how many certificates are accepted from how deep a path may be, and orders the checks so an unknown issuer is reported as such. Next numbers unchanged (syscall 30, error 21, kind 11, protocol operation 9, status 15). New notes on tests that asserted a missing capability, a peer playing several hosts, frame checks in the peer, measuring the real network before predicting it, and the Internet as smoke-only; the note on firmware frames before the guest corrected (seen on macOS too).
- M27 — HTTPS to public sites: complete (commit `21d829d`); `BUILD_SPEC.md` then revised for M27 lessons. 0.5 is reached, and no milestone is planned after it: the direction stated after M26 (a proper OS, starting with output beyond the serial console) is recorded as a planning note, not a plan. The next plan inherits HTTPS that works with most public sites (32 of 35 measured), refusing split handshake messages (Meta's, an `embedded-tls` limit), TLS 1.2-only servers, and other suites or groups; Mozilla's store updated only deliberately, with no revocation; unaudited RSA encoding checks; a 64 KiB stack and 120 pages for every program; output on COM1 only, with the bootloader's framebuffer unused; GitHub CI not run since M25; and unchanged next numbers (syscall 30, error 21, kind 11, protocol operation 9, status 15). New notes on test dependencies reaching the target build, running the guest's library against real servers on the host, size probes the compiler cannot fold, mutations that need a hand-built bad case, OpenSSL's odd RSA sizes, fixtures with a capture time, and ABI limits that break a test's setup.
- Releases (after M27, not a milestone): v0.2.0, v0.3.0, and v0.4.0 published after the fact from `release/0.N` branches, each one release commit (version, `Cargo.lock`, the banner from the crate version, notes) on the commit that reached its horizon (`0b97f12`, `6ab4a09`, `d70116a`), each verified by CI on GitHub before its tag and by a local boot of its image; `main` merges the branches for their notes. v0.5.0 is released from `main`. v0.2.0's notes record M10's console-input defect (fixed in M11), which GitHub's runner did not hit.
- Cleanup (after M27, not a milestone): the whole codebase cleaned with no new features or ABI change, then a follow-up on the gaps a review found; released as v0.5.1 from `main`.
- 0.5.2 patch (after the cleanup, not a milestone): the `wcd` denial-of-service fix and RUSTSEC-2026-0387 recorded as an exception; released as v0.5.2 from `main`.
- 0.5.3 patch (not a milestone): the same denial-of-service fix in `netd`, and third-party notices with each release.
