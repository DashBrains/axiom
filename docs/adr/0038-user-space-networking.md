# ADR 0038: User-space networking and application protocols

- Status: accepted
- Date: 2026-12-28

## Decision

Run the network stack as a selected user-space service. Clients receive
an explicit service capability, and the service receives only the device
authority it needs. Keep the client protocol distinct from the kernel ABI.
Network state machines take time and input from their caller so host tests
can drive them without a live network. Validate packets before using their
fields or learning state. Bound queues, retries, and request deadlines.
Keep backpressure and device failure visible to clients.

Keep HTTP and TLS in user-space client libraries. The network service
carries their bytes. Parse HTTP response framing incrementally. Reject
ambiguous lengths and incomplete framed bodies. `fetch` writes a new
temporary file and attempts replacement only after a complete successful
response. It reports a storage failure if replacement or sync fails.

## Why and alternatives

Putting the stack in the kernel would make network parsing privileged.
Putting HTTP into the service would require it to know application protocol
policy. A separate per-connection channel gives the current client a scoped
stream with backpressure. A single default route serves the current one-link
configuration. A routing table adds no capability to that configuration.

## Consequences

The prototype learns configuration through DHCP and gives it up when the
lease expires. DNS checks the configured server and matches the question and
transaction, with bounded parsing and lookup time. Each TCP receive accepts
only in-order bytes within its window and retries within a bound. On-link
IPv4 traffic resolves the destination by ARP. Off-link traffic resolves the
configured on-link router. A failed device leaves the service's active
wait set. The service checks on a timer whether it works again, but nothing
resets or reinitializes it.

## Until replaced

- The supervisor and network driver host replace the fixed grant slot for discovery and the kernel's raw-frame handle for device access.
- Network service growth replaces the client-only TCP and copied stream path with listening, shared-memory data paths, greater capacity, and per-client policy.
- IPv6 extends the IPv4-only addressing scope and adds AAAA resolution.

## Evidence and history

See [Axiom design](../DESIGN.md) and N1–N6 and N8 in
[Invariants](../invariants.md). [`net-stack`](../../system/networking/stack/src/lib.rs),
[`net-protocol`](../../protocols/network/src/tests.rs), and
[`http-client`](../../system/networking/http/src/tests.rs) have host tests.
The `netd`, `dns`, `tcp`, `http`, `route`, and `ping`
[QEMU cases](../../tools/test-serial.sh) cover the prototype. A stalled
transfer has an idle timeout. The current service also has client stalls
recorded in [the security policy](../../SECURITY.md).

Restates
[0024](../archive/adr/0024-the-network-service.md),
[0025](../archive/adr/0025-udp-dhcp-and-dns.md),
[0026](../archive/adr/0026-tcp-and-connection-channels.md),
[0027](../archive/adr/0027-http-client-and-fetch.md), and
[0030](../archive/adr/0030-routing-and-user-networking.md).
