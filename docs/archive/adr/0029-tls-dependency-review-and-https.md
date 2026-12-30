# ADR 0029: TLS: the dependency review, and HTTPS in `fetch`

- Status: accepted (M25); amended by ADR 0031 (M27: public sites, P-384 and RSA, the public store, chains of five, a 64 KiB stack, 120-page programs)
- Date: 2026-10-06

## Context

M25 adds HTTPS to `fetch`. The plan required a dependency review before
any code: the guest's TLS library and its cryptography, the memory it
needs, and the test peer's TLS library and certificates. It also set a
stop condition: if nothing passes, or nothing fits user space without a
kernel change the review cannot justify, stop and report.

The constraints come from earlier milestones:
- **User programs** have no heap, at most 48 pages of segments, and a
  16 KiB stack (R5).
- **Ring 3 has no x87 or SSE** (ADR 0012), and the target is soft-float.
- **The boot archive must be byte-identical across hosts** (ADR 0014).
- **Connections carry** at most 255 bytes per `DATA` message (ADR 0026).
- **Time and random bytes** come from `time` and `random`, which fail
  explicitly (ADR 0028).

All evidence below was gathered by building candidates for
`x86_64-unknown-none` with the pinned toolchain, in a scratch crate
outside the repository, and by reading their source.

## Review

### The guest's TLS library

| Candidate | Finding | Verdict |
|---|---|---|
| `rustls` 0.23 + `ring` or `aws-lc-rs` | Audited (Cure53, 2020, with `ring` and `webpki`). Needs an allocator. Its crypto providers compile C and assembly with the host's C compiler (Apple clang on macOS, gcc in the CI container), so the boot archive could not stay identical across hosts, and they target a soft-float, no-OS build poorly. | Rejected |
| `rustls` + `rustls-rustcrypto` | Pure Rust, but the provider is `0.0.2-alpha` and unaudited. Still needs an allocator, and is the largest option. | Rejected |
| `embedded-tls` 0.19.0, its `rustpki` verifier | Its verifier checks signatures along the chain, the validity times, and the hostname. It does not check that an issuer is a CA (basicConstraints), so a leaf could sign a forged leaf. It also calls `unwrap()` on server-supplied data. | Verifier rejected |
| `embedded-tls` 0.19.0, its `webpki` verifier | Pins `rustls-webpki` 0.101.7 with `ring`: C again, and affected by RUSTSEC-2026-0098. | Verifier rejected |
| **`embedded-tls` 0.19.0 with our verifier on `rustls-webpki` 0.103.15** | Pure Rust and `no_std`, with no allocator. Its RustCrypto primitives include `aes-gcm`, reviewed by NCC Group in 2020 with no findings. Certificate checks go to `rustls-webpki`, which the Cure53 audit covered: RFC 5280 path building with basicConstraints, extended key usage, validity, name constraints, and subject names. 0.103.15 is past every 2026 advisory (0049, 0098, and the `bit_string_flags` panic fixed in 0.103.13). | **Chosen** |

**What `embedded-tls` is, as reviewed:**
- **Protocol:** a TLS 1.3 client only (RFC 8446).
- **Algorithms:**
  - key exchange: `secp256r1` only;
  - one cipher suite chosen at compile time;
  - signature schemes: ECDSA P-256 with SHA-256 (RSA-PSS only with an allocator).
- **Licensing and dependencies:** Apache-2.0; its `unsafe` is in RustCrypto dependencies.
- **Not audited.** Mitigations:
  - certificate decisions are `rustls-webpki`'s;
  - every primitive is RustCrypto's;
  - an error anywhere ends the connection.
- **Weaknesses found:**
  - its ServerHello parser ignores the legacy version and the selected cipher suite;
  - it does not recognize a HelloRetryRequest.

  These are not exploitable for a downgrade, because the client never speaks TLS 1.2. A server that answers with another version or suite cannot complete the TLS 1.3 key schedule, so the handshake fails. That failure is a generic handshake error, and the tests show it.

**Measured** (a probe with the full client: handshake, AES-GCM, P-256 ECDH and ECDSA, SHA-256 and HKDF, and our `rustls-webpki` verifier):

| Build | Code | Data | BSS |
|---|---|---|---|
| `opt-level = 3`, LTO | 69 KiB | — | — |
| `opt-level = 3`, no LTO, software backends (the workspace's profile) | 194 KiB | 5 KiB | 21 KiB |
| `opt-level = "s"`, no LTO, software backends | 158 KiB | 7 KiB | 22 KiB |

The BSS is the record buffers. The disassembly holds no `xmm`, `ymm`, `pclmul`, or `aesenc` instruction.

**RustCrypto picks hardware backends at run time.** AES-NI, CLMUL, and SHA-NI need SSE, which ring 3 does not have. Under the workspace's profile LLVM even crashed compiling `polyval`'s CLMUL path, and `sha2`'s SHA-NI path in a debug build, for this target. Their switches force the portable backends:
- `--cfg aes_force_soft --cfg polyval_force_soft`, set for `x86_64-unknown-none` in `.cargo/config.toml`;
- `sha2`'s `force-soft` feature, set by `tls-client`.

`fetch`'s disassembly holds no `xmm`, `ymm`, `pclmul`, `aesenc`, or `sha256rnds` instruction.

*Amended with ADR 0059:* ring 3 now has SSE2, and `fetch` is built for `x86_64-axiom-user`, so its disassembly holds `xmm` registers. The portable backends stay, with the same switches for that target, so that what runs does not depend on the CPU. Without the two `--cfg` switches, the present versions also choose no hardware backend, because `cpufeatures` finds no feature on a target without an operating system. An update could change that. `tools/check-programs.sh` therefore refuses every AES, carry-less multiply, SHA, and AVX instruction in the programs of a release image.

### Memory

TLS state lives in the program, never in the kernel. Its buffers are statics:
- a 16,640-byte read record buffer (a full record plus overhead);
- a 4,096-byte write record buffer;
- a 4,096-byte copy of the server's certificate (P-256 certificates are
  under 1 KiB), kept for `CertificateVerify`;
- the trust anchors, at most 4,096 bytes.

There is no allocator: `embedded-tls` and `rustls-webpki` (without `alloc`) need none. Three constants change, by measurement:

- **`abi::process::MAX_PROGRAM_PAGES`: 48 → 96** (384 KiB; R5). `fetch` with TLS needs about 60 pages of segments, more than 48 allow. The loader and the packer share the constant, so they move together. The user window has room: programs link at the window's 256 MiB mark, in a 1 GiB window.
- **The RAM file system's data budget: 1 → 2 MiB** (`filesystem::LIMITS`). `/bin` lives there, and the programs grow from about 0.5 to about 0.75 MiB. `spawn`'s test also needs a file one byte larger than `MAX_PROGRAM_BYTES` beside them.
- **The kernel heap: 2 → 4 MiB.** It holds that budget, plus a program's image while it loads (ADR 0013). That is 512 more frames out of about 60,000.

Each is one constant with its documentation. Raising them is the smallest change that fits; a user heap would be a new mechanism that nothing else needs yet.

*Found while implementing (M25):*
- **`abi::process::STACK_PAGES`: 4 → 8** (16 → 32 KiB). The first HTTPS fetch overflowed the 16 KiB stack into its guard page (a contained page fault). Measured by the `https` case:
  - 20 KiB fails when verifying through an intermediate (path building recurses);
  - 24 KiB passes every check.

  32 KiB leaves at least 8 KiB of margin.
- **`tls-client::MAX_CHAIN` is 2** (the leaf and one intermediate), so the deepest path accepted is the depth measured. That is what public servers commonly send. A deeper chain is refused (`Chain`); allowing one needs measuring again.
- **`fetch` measured:** 216,575 bytes of code, 37,032 of data, and 24,840 of BSS (about 68 pages of the 96). The file is 261,008 bytes, and the boot archive grew from 505 KB to 716 KB.

### The test peer's TLS library and certificates

- **`netpeer`** (a host tool, never in the archive) uses `rustls` 0.23.45 with `ring`: a `ServerConnection` per connection, fed from its own TCP endpoint (ADR 0023). Host tests run the guest's own TLS client against it in memory, as M21–M23 did.
- **The certificates are made once, by a script** (`tools/netpeer/certs/make.sh`, OpenSSL 3), and committed: certificates and their private keys, all P-256, all test-only. Key generation is random, so certificates are regenerated only deliberately, never in CI. Their windows sit around the tests' pinned date, 2024-02-29:

  | Certificate | Purpose |
  |---|---|
  | `ca` | the trust anchor, 2024-01-01 to 2036-01-01 |
  | `intermediate` | a CA under `ca`, for a two-level chain |
  | `valid` | `peer.axiom.test` and `10.0.2.2`, 2024-01-01 to 2036-01-01 (so the smoke test, on today's date, also passes) |
  | `via-intermediate` | the same names, issued by `intermediate` |
  | `wrong-name` | `other.axiom.test` |
  | `expired` | until 2024-02-28 |
  | `not-yet-valid` | from 2024-03-01 |
  | `unknown-issuer` | issued by a CA outside the anchors |
  | `not-a-ca` | issued by `valid`'s key, a leaf acting as a CA |

  A bad signature is made at serving time, by flipping the last byte of `valid`'s signature.
- **The trust anchors are a versioned resource on `/disk`:** `/disk/etc/anchors`, added from the committed file to the volumes of the sessions that use HTTPS: a new disk kind, `fat-tls`, used by the `https` case, the interactive `ping` session, and `run-qemu.sh`. `mkfatdisk` creates an extra file's missing parent directory. The fixture volumes the other cases use stay as they were. An `etc/` in their root would shift the nearly-full volume's exact cluster arithmetic, which `edit` and `fat-write` check (found by CI). The format, version 1:
  1. `AXTA`, then a version byte (1) and a count byte (1–4);
  2. per anchor, the subject and the subjectPublicKeyInfo contents, each with a 16-bit little-endian length: what `rustls-webpki`'s `TrustAnchor` holds. No name constraints.

  `netpeer` regenerates it from `ca.der` with `rustls-webpki`'s `anchor_from_trusted_cert`, and a host test checks that the committed file matches. The only anchor is the repository's test CA, whose private key is public. **Axiom trusts nothing real yet.**

## Decision

- **`tls-client`** (`system/networking/tls`, `no_std`, host-tested):
  - wraps `embedded-tls` with a verifier on `rustls-webpki`: path building to the anchors, server-auth usage, validity at `time()`, the hostname (or an IP address), and the TLS 1.3 `CertificateVerify` signature over the transcript;
  - provides the one signature algorithm (ECDSA P-256, SHA-256) as a thin adapter over `p256`'s verifier: glue, not cryptography;
  - parses the anchors format;
  - provides an RNG adapter over a caller's source of random bytes.
- **What a connection is:**

  | | Supported |
  |---|---|
  | Protocol | TLS 1.3 only |
  | Cipher suite | `TLS_AES_128_GCM_SHA256` only |
  | Key exchange | `secp256r1` only |
  | Signatures (handshake and certificates) | `ecdsa_secp256r1_sha256` only |
  | SNI | sent |
  | Not supported | PSK, 0-RTT, client certificates, ALPN, renegotiation, RSA |
- **`fetch https://…`** (port 443 by default) runs TLS over its connection channel, with the same bounds and timeouts as plain HTTP, and feeds the decrypted bytes to the same `http-client` parser.
- **It fails closed** before connecting if:
  - `time()` or `random()` is unavailable;
  - the anchors are missing or malformed;
  - a random-byte refill fails mid-handshake (it exits).

  It never falls back to plain HTTP.
- **`netpeer` serves TLS on ports 443 and 4431–4439:**

  | Port | Behavior |
  |---|---|
  | 443 | `valid`, with the HTTP paths of port 80 |
  | 4431 | `wrong-name` |
  | 4432 | `expired` |
  | 4433 | `not-yet-valid` |
  | 4434 | `unknown-issuer` |
  | 4435 | a bad signature |
  | 4436 | `not-a-ca` |
  | 4437 | a scripted TLS 1.2 ServerHello: the downgrade |
  | 4438 | `via-intermediate` |
  | 4439 | `valid`, but the stream is cut without `close_notify` |
- **The archive stays identical across hosts through two build changes**, both in `tools/build-image.sh`, the one script that builds the programs. The Ubuntu container check found two differences in `fetch`, the first program built with external crates:
  - **Registry paths.** Panic locations in crates from the registry carry the builder's cargo home (`/Users/<name>/.cargo/registry/src/…` on macOS, elsewhere in the container). The script passes `--remap-path-prefix=<cargo home>=/cargo` for `x86_64-unknown-none`, so they read `/cargo/registry/src/<index>/<crate>-<version>/…`. Workspace crates already had relative paths. Cargo's `trim-paths` was tried first: as in M23 (ADR 0014), it changed `edit`'s code on Linux only.
  - **Crate metadata.** Cargo mixes the host triple into the `-C metadata` of host units (build scripts, proc macros), and from there into every crate that depends on one: every program (each has a `build.rs`), `heapless`, `portable-atomic`, `generic-array`, and the RustCrypto crates above them. rustc derives symbol hashes from it and orders generic instances by symbol name, so the order, and LLVM's code with it, differed between hosts (`fetch`'s `.text` by 192 bytes). Earlier archives matched by chance: a program needs two instances whose order depends on the hash, and `edit`'s two `write_char`s were the only pair, which is why `trim-paths`, by changing every hash, changed `edit`. The script now sets `RUSTC_WRAPPER=tools/rustc-stable-metadata.sh`, which replaces `-C metadata` for target crates with a hash of the package, version, crate name and type, and features. Host units are untouched. Within one program's graph these are unique, since features resolve per package; a clash would fail the build loudly. Cargo does not fingerprint the wrapper, so artifacts built before it existed were removed once by hand. The script's remap flag keeps its builds apart from any other build of the same crates.

  Checked: macOS and the container build byte-identical programs and the same archive.

  *Amended with ADR 0059:* the script passes these flags for `x86_64-axiom-user`, and also remaps the library source, because `core` and `alloc` are built with the programs. The wrapper covers the two like every other crate.

### Tests

- **Host:**
  - `tls-client` (6):
    - the committed anchors;
    - valid chains by name, by address, and through an intermediate, at the pinned date and today;
    - every bad certificate, by reason (including the edges of the window);
    - a raw public key and a mismatched SNI;
    - `CertificateVerify` against the transcript, a damaged signature, and another scheme;
    - the anchors format, round trip and every truncation.
  - `netpeer` (5 new):
    - the guest's own client against the server on every port, in memory: TLS 1.3 fetches, each refusal by reason, the downgrade, and a cut stream;
    - the committed anchors are made from `ca`;
    - the downgrade's bytes.
  - `http-client`: `https://` URLs and the `Host` port.
  - `mkfatdisk`: an extra file in a new directory.
  - `fs-negative` now fills the RAM file system's larger budget with as many files as it takes.
- **`https` (QEMU, two boots with the NIC, on a fresh writable volume):**
  - **Boot 1** (RDRAND, 12 checks):
    - TLS 1.3 fetches: small; 20,000 bytes saved and read back; by address; through the intermediate; a close-delimited body after `close_notify`;
    - every bad port refused by reason, with `fetch` printing why;
    - a refused save leaves no file and no `.part`;
    - without `close_notify`, a close-delimited body is refused and a framed one completes;
    - HTTPS refused before connecting with the clock hidden and with `random` failing, while HTTP works;
    - counts at baseline.

    QEMU's RTC cannot be made invalid: `-rtc base=1969-…` still reads as 2069, because QEMU keeps century 20. So the test kernel hides the clock with a test-only switch (`wall_clock::HIDDEN`), as M24 injected RDRAND failures.
  - **Boot 2** (`-cpu qemu64`): HTTPS refused (no entropy source), HTTP works.

  The harness checks every printed refusal and the peer's log: seven TLS 1.3 handshakes with `TLS13_AES_128_GCM_SHA256`, each request, and the downgrade. The host lists the saved files and `etc/anchors`, and finds the volume clean.
- **`ping`** (interactive) also fetches over HTTPS.

## Consequences

- **What now exists:** HTTPS downloads from the test peer, with certificates checked by an audited verifier, and no allocator in user space.
- **Limits:**
  - TLS 1.3 with one suite, one group, and one signature algorithm, so most of the Internet's servers would need more;
  - `embedded-tls` itself is unaudited;
  - the trust anchors are a test CA on a writable volume;
  - programs may be twice as large, every user stack is twice as large, and the RAM file system and heap are twice as large;
  - the server may send one intermediate at most.
- **Revisit** these when a second program needs TLS (a shared library service), or when real servers matter (RSA, P-384, more suites).
