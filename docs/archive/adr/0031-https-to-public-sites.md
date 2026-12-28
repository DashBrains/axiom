# ADR 0031: HTTPS to public sites: the review

- Status: accepted (M27); amends ADR 0029; amended in 0.5.1 (the store and
  the verifier updated for two advisories)
- Date: 2026-10-17

## Context

M26 reached the Internet, and every public site refused HTTPS:
- they send more certificates than `MAX_CHAIN` (2);
- the guest verifies only ECDSA P-256 with SHA-256;
- it trusts only the repository's test CA (ADR 0029).

M27 asked for a review first, measured against real sites' handshakes and
certificate chains, before any code. The constraints are ADR 0029's:
- no heap in user programs;
- no SSE in ring 3;
- a boot archive identical across hosts, so no C or assembly;
- `fetch` at about 69 of 96 pages, with a 32 KiB stack.

## What real sites need

The evidence in this section was gathered on the host on 2026-10-16, before
any code; the measurements after it, on 2026-10-17.

### Handshakes

`openssl s_client` connected to 35 popular sites, offering only what
the guest offers: TLS 1.3, `TLS_AES_128_GCM_SHA256`, and the `secp256r1`
group with its key share. The sites:

- **ECDSA certificates:** www.google.com, www.youtube.com,
  www.facebook.com, www.wikipedia.org, github.com, cloudflare.com,
  letsencrypt.org, example.com, www.netflix.com, stackoverflow.com,
  www.yahoo.com, www.whatsapp.com, www.bing.com, www.cnn.com.
- **RSA certificates:** www.amazon.com, www.apple.com, www.microsoft.com,
  www.reddit.com, x.com, www.linkedin.com, www.bbc.co.uk,
  www.nytimes.com, www.mozilla.org, www.rust-lang.org, crates.io,
  docs.rs, duckduckgo.com, www.ibm.com, www.gov.uk, www.debian.org,
  www.kernel.org, www.python.org, www.instagram.com, www.paypal.com,
  www.ebay.com.

What the probe found:
- **The suite and group are enough.** With RSA-PSS offered too, all 35
  completed the handshake with that one suite and group. RFC 8446 §9.1
  makes both mandatory for servers. No site needed
  `TLS_AES_256_GCM_SHA384`, `TLS_CHACHA20_POLY1305_SHA256`, or X25519.
- **No HelloRetryRequest can happen.** The guest offers one group and
  sends its key share. A server asks for a retry only for a group the
  client offered without a share. `embedded-tls` has no HelloRetryRequest
  support, so this is the reason to keep one group.
- **ECDSA alone is not enough.** Offering only ECDSA signatures, 18 of
  the 35 failed, including www.rust-lang.org, crates.io, docs.rs,
  www.python.org, www.kernel.org, and www.debian.org. They have only RSA
  certificates, and sign the handshake with `rsa_pss_rsae_sha256`. The
  others signed it with `ecdsa_secp256r1_sha256`, or (www.cnn.com)
  `ecdsa_secp384r1_sha384`.

### Certificate chains

`rustls-webpki` built each site's path against Mozilla's store
(`webpki-roots` 1.0.9) on the host:

| | Seen |
|---|---|
| Certificates sent | 2 to 4 (up to 7,079 bytes of DER, www.ebay.com) |
| Intermediates on the path | 1 or 2 |
| Extra certificates | cross-signed roots the path does not use (signed with RSA) |
| Certificate signatures | ECDSA P-256 and P-384 with SHA-256 or SHA-384; RSA PKCS#1 v1.5 with SHA-256 or SHA-384 |
| RSA keys | 2,048, 3,072, and 4,096 bits |
| Anchors reached | 12 ECDSA P-384, 23 RSA |
| Largest leaf | 1,637 bytes |

Every ECDSA chain needs P-384: its intermediates are signed by P-384
roots. No certificate was signed with RSA-PSS or SHA-512.

## Decisions

### Trust anchors: Mozilla's store, pinned through `webpki-roots`

- **Source:** `webpki-roots` 1.0.9 (CDLA-Permissive-2.0). It is generated
  from CCADB's report of Mozilla's included CA certificates, holds the
  roots trusted for TLS servers, and is deterministic. Pinned by its
  exact version and checksum in `Cargo.lock`. It holds 121 anchors
  (54,448 bytes of subjects, keys, and constraints), one of them with
  name constraints.
- **How it reaches the guest:** a host tool writes it to a file, built
  when the data disk is built (`netpeer --write-anchors FILE --public`),
  with the test anchors added. It is never compiled into a program, and
  never fetched at run time.
- **Updating** is deliberate: change the pinned version, check the
  difference, and record it here. There are no automatic updates.
  - *Amended in 0.5.1:* RUSTSEC-2026-0381 and RUSTSEC-2026-0382 (both
    2026-10) concern intermediates of the emSign ECC Root CA - G3 whose
    private keys are public. `webpki-roots` 1.0.10 removes that root,
    the only difference from 1.0.9 (checked by writing both public
    files: 124 anchors in 56,034 bytes before, 123 in 55,803 after), and
    `rustls-webpki` 0.103.16, the guest's verifier, rejects paths through
    those intermediates. Both are pinned at those versions.
  - *Amended in 0.5.2:* RUSTSEC-2026-0387 (2026-10-23): operations in
    `crypto-bigint` meant to be constant-time can branch on secret
    values, depending on the compiler and CPU; only 0.7.6 and later are
    fixed. Here it reaches the ephemeral P-256 key of each handshake
    (through `p256`'s scalar arithmetic); certificate and RSA checks use
    public values only. No release reaches a fixed version: `embedded-tls`
    0.19.0, the latest, requires `p256` 0.13 and `ecdsa` 0.16, which
    require `crypto-bigint` 0.5, and its newer work is unreleased. The
    advisory is ignored in `deny.toml` with that reason, until the TLS
    stack is upgraded or replaced.
- **Format:** `AXTA` version 2.
  - A 16-bit count, then per anchor its subject, key, and name
    constraints (empty for none), each with a 16-bit length.
  - At most `MAX_ANCHORS` anchors in `MAX_ANCHORS_FILE` bytes, sized by
    measurement below.
  - Version 1 is refused: its only reader was `fetch`, and the test
    anchors are rewritten.
  - Sizes: the public file (121 roots and the 3 test roots) is 56,034
    bytes; the tests' file is 860 bytes. `MAX_ANCHORS` is 160 and
    `MAX_ANCHORS_FILE` 65,536.
- **The tests keep their own anchors:** the test PKI's roots only, so no
  test depends on the public store.
- **Not here:** Mozilla's distrust-after dates and other policy outside
  the anchors (CCADB carries them; `webpki-roots` does not), revocation,
  and Certificate Transparency.

### Signatures

Every certificate decision stays `rustls-webpki`'s; we provide the
algorithms it asks for:

| Algorithm | For | From |
|---|---|---|
| ECDSA P-256 with SHA-256 or SHA-384 | certificates; the handshake with SHA-256 only | `p256` 0.13.2 (already used) |
| ECDSA P-384 with SHA-256 or SHA-384 | certificates; the handshake with SHA-384 only | `p384` 0.13.1, the same RustCrypto generation (shares `elliptic-curve` 0.13.8, `ecdsa` 0.16.9, `primeorder` 0.13.6) |
| RSA PKCS#1 v1.5 with SHA-256, SHA-384, or SHA-512 | certificates | arithmetic from `crypto-bigint` 0.5.5 (already in the tree, under `p256`); the encoding checks written here |
| RSA-PSS (`rsae`) with SHA-256, SHA-384, or SHA-512 | handshake and certificates | likewise |

- **The handshake** takes `ecdsa_secp256r1_sha256`,
  `ecdsa_secp384r1_sha384`, and `rsa_pss_rsae_sha256`, `_sha384`, and
  `_sha512`, each only with a matching key. PKCS#1 v1.5 is refused there,
  as RFC 8446 §4.4.3 requires.
- **What the guest advertises** comes from `embedded-tls`'s
  configuration: those, plus PKCS#1 v1.5 for certificates, plus
  Ed25519, which no public CA issues. A server choosing Ed25519 is
  refused (`Scheme`).

**RSA without a heap.** The choice for RSA:

| Option | Code added to `fetch` (opt-level 3) | Other cost | Decision |
|---|---|---|---|
| `rsa` 0.9.10 (RustCrypto) | about 73 KB | a heap: a global allocator in `fetch` over a static region (64 KiB); its one advisory (RUSTSEC-2023-0071, Marvin) is about private-key operations | Rejected |
| `crypto-bigint` 0.5.5 modular arithmetic, with RFC 8017's encoding checks written here | about 10 KB | about 200 lines of our own code, unaudited | **Chosen** |

- **Why ours:** verification needs only `s^e mod n` and a comparison of
  encodings, with public values only (no timing concerns). It keeps user
  programs without a heap, and it is 60 KB smaller.
- **How it is checked:**
  - PKCS#1 v1.5 is checked by building the whole expected encoding and
    comparing, never by parsing it (so no Bleichenbacher-style forgery).
  - PSS follows RFC 8017 §9.1.2 step by step, with the salt as long as
    the hash (RFC 8446 §4.2.3).
  - Keys are 2,048 to 4,096 bits, with an odd exponent of at least 3
    that fits in 32 bits.
  - Host tests compare it with `ring`'s RSA (signing with the test
    keys of 2,048, 3,072, and 4,096 bits, and a 2,049-bit one for PSS's
    shorter encoding), with encodings broken by hand and signed with the
    raw private key, and with real public chains. They live in
    `netpeer`, which already has `ring`: in `tls-client`, a test
    dependency whose features differ from the guest's (the `rsa` crate's
    `digest` with `alloc`, `webpki-roots`'s `rustls-pki-types`) made
    cargo's per-package feature resolution (ADR 0001) build `fetch`'s
    crates with `std`, or link two variants of one crate.
- **No advisory** in the RustSec database (checked 2026-10-16) affects
  `p384`, `crypto-bigint`, `ecdsa`, `elliptic-curve`, or `webpki-roots`.
- **No SIMD:** neither crate chooses SIMD at run time. A scratch build of
  each for the target had no SIMD instruction; the program is checked
  again.

### Chains

- **How many certificates are taken:** up to `MAX_CHAIN` = 5, the leaf
  and four more, apart from how deep a path is. Servers send unused
  cross-signed roots, and `rustls-webpki` ignores what the path does not
  need.
- **Depth:** a path uses at most the certificates sent, so its depth is
  bounded by the same number. The stack is measured at that worst case
  below.
- **The order of checks:** the count, then the path to an anchor
  (`UnknownIssuer` for a site the store does not hold), then the name,
  then `CertificateVerify`.
- **The leaf copy** (`MAX_CERTIFICATE`, 4,096 bytes) is unchanged.

### The test PKI

`netpeer`'s certificates stay the anchors of every test, and gain:
- an RSA chain (a 4,096-bit root, a 2,048-bit intermediate and leaf,
  PKCS#1 v1.5 with SHA-256, and RSA-PSS in the handshake);
- a P-384 chain (ECDSA with SHA-384 throughout);
- a deep chain: a P-256 leaf signed with SHA-384 by a P-384
  intermediate, under two RSA intermediates, under the RSA root, sent
  with an unused extra certificate (five certificates, three
  intermediates);
- a chain of six certificates (refused by count);
- bad signatures on the RSA and P-384 leaves.

`make.sh` makes only what is missing, so the M25 certificates are not
remade.

## Measured once the code existed

### Memory

- **Pages:** `fetch` takes 114 pages: 80 of code (P-384 added about 88
  KB, RSA about 10 KB) and 34 of data and statics (the 64 KiB anchors
  buffer and the anchor table). Over the 96 allowed, so
  `MAX_PROGRAM_PAGES` is now 120 (rule 9, like ADR 0029's change).
  Not 128: the largest program file must stay under the RAM file
  system's 512 KiB per file, which `spawn`'s check of an oversized file
  relies on.
- **The stack**, measured by shrinking it until the `https` case failed:
  40 and 44 KiB fail (contained page faults in the guard page, through
  RSA keys and the deep chain), and 48 KiB passes. `STACK_PAGES` is now 16
  (64 KiB) for margin, as ADR 0029 chose 32 KiB over a measured 24.
  Every program gets it.
- **The heap** and RAM budget are unchanged.
- **No SIMD:** `fetch` has no SIMD instruction.

### The real Internet

The smoke test (`run-qemu.sh --internet`, 2026-10-17) saved over HTTPS:

| Site | What it covers |
|---|---|
| www.python.org | RSA 2,048, one intermediate |
| www.microsoft.com | RSA 4,096 with SHA-384, two intermediates |
| www.ebay.com | RSA 3,072 with SHA-384, four certificates sent |
| www.cnn.com | P-384 leaf and handshake |
| letsencrypt.org | P-256 leaf signed with SHA-384, two P-384 intermediates, four sent |
| example.com | four sent, one cross-signed root unused |
| crates.io, github.com, www.google.com | RSA, and P-256 under P-384 |

www.rust-lang.org and www.wikipedia.org completed TLS and answered with
redirects.

On the host, the guest's own TLS code (`tls-client` with the public
store) completed the handshake with 32 of the 35 sites above.

Two kinds of server are refused:
- **Meta's servers** (www.facebook.com, www.instagram.com,
  www.whatsapp.com) split the Certificate message across two records,
  which `embedded-tls` cannot reassemble. `fetch` says `the server's
  certificate message could not be parsed`. Fixing it means changing
  `embedded-tls`, which no release (0.19.0 is the latest) does.
- **TLS 1.2-only servers** (badssl.com's) answer with an alert, as
  before.

## Consequences

- **What now exists:** HTTPS to most public sites, with every
  certificate decision `rustls-webpki`'s, against Mozilla's store pinned
  through `webpki-roots`. User programs still have no heap.
- **Limits:**
  - one suite and one group; servers that need others are refused
    (none of the 35 measured did);
  - handshake messages split across records are refused (Meta);
  - our own RSA encoding checks are unaudited, though cross-checked;
  - no revocation, Certificate Transparency, or Mozilla's
    distrust-after dates;
  - the store changes only with `webpki-roots`, deliberately;
  - every program's stack is 64 KiB, and programs may use 120 pages, for
    one program's needs.
