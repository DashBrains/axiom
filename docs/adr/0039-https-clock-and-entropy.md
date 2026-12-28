# ADR 0039: HTTPS authentication, clock, and entropy

- Status: accepted
- Date: 2026-12-28

## Decision

HTTPS in `fetch` requires a usable clock, a source of random bytes, and
valid trust anchors. Authentication requires a verified certificate path,
a match for the requested name or IP address, and proof over the handshake
transcript. The wrapper checks the verifier's authenticated state before
returning a usable connection. An HTTPS failure ends the request without falling back to HTTP.

Review TLS dependencies before changing them. Exercise the certificate and
handshake checks on the target and measure the memory and stack use with
the deepest supported chain. Keep test trust anchors independent of the
public store. Update the public store deliberately from pinned inputs.

Time and entropy report when their source is unavailable. Requesting random
bytes either fills the buffer or returns an error. When `netd` falls back to
predictable identifiers, it reports that choice. The TLS client requires
random bytes from the entropy interface.

## Why and alternatives

A completed transport handshake alone cannot establish server identity.
The prototype chose a bounded, allocator-free guest client with certificate
policy delegated to `rustls-webpki`. The rejected providers in the original
review required an allocator, could not meet the soft-float target and
archive constraints, or lacked needed certificate checks. Revisit those
constraints when the target supports allocation and vector state. The
prototype selected the CPU's random instruction over a second VirtIO
transport because it needed less kernel code.

## Consequences

The current implementation uses `embedded-tls`, `rustls-webpki`, and
portable backends. Its public store comes from a pinned Mozilla-derived root
list. Development images add test roots. Tests trust only test roots.
The RTC reading and ticks depend on the platform's clock. The entropy
interface trusts RDRAND on the current x86-64 target. The current TLS
implementation has a recorded dependency exception in
[`deny.toml`](../../deny.toml). Its custom RSA verification encoding checks
are host cross-checked and unaudited. Its support is limited to TLS 1.3 and
does not cover split handshake records, revocation, Certificate Transparency,
or Mozilla distrust-after policy.

## Until replaced

- The service cutover moves CMOS reads to the time service.
- Network service growth adds clock synchronization to replace the boot-reading-only clock policy.
- The TLS stack replacement retires the recorded dependency exception and remeasures the stack. It keeps authentication, explicit source failures, and the regression tests.

## Evidence and history

See D7–D8 and N7 in [Invariants](../invariants.md) and
[Axiom design](../DESIGN.md). [`cmos-rtc`](../../kernel/cmos-rtc/src/tests.rs),
[`tls-client`](../../system/networking/tls/src/tests.rs), and
[`netpeer`](../../tools/netpeer/src/tls/tests.rs) provide host coverage.
The `clock` and `https` [QEMU cases](../../tools/test-serial.sh) exercise
the prototype. Authentication state regressions have host coverage. The
QEMU suite covers certificate and TLS shutdown failures. Internet
smoke results describe the sites and time tested.

Restates the clock and randomness interface from
[0028](../archive/adr/0028-wall-clock-time-and-entropy.md), and the dependency,
trust, and authentication decisions from
[0029](../archive/adr/0029-tls-dependency-review-and-https.md) and
[0031](../archive/adr/0031-https-to-public-sites.md).
