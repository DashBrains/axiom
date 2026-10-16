# ADR 0025: UDP, DHCP, and DNS in the network service

- Status: accepted (M21)
- Date: 2026-10-03

## Context

M20 built the network service (`netd`, ADR 0024) with a static address,
no IPv4 broadcast, and a protocol of two requests (`STATUS` and `PING`).
M21 adds UDP, takes the address from DHCP, and resolves names with DNS
against `netpeer`'s servers (ADR 0023).

Questions this milestone had to settle:
- where the new layers live;
- whether clients get UDP themselves;
- how far broadcast goes;
- how the stack runs without an address;
- the protocol's version;
- what DHCP and DNS do with bad or missing answers.

## Decision

### Where the code lives

- **Layers in `net-stack`:** the new code goes in the host-tested,
  allocation-free library next to M20's layers:
  - `udp` (parsing and checksums);
  - `dhcp` (messages and the client's state machine);
  - `dns` (messages, parsing, the cache, and a resolver).

  None of them sends anything itself. Each returns the next message, and
  `netd` sends it through the stack, so both run on the host against
  crafted input and simulated time.
- **No kernel change.** `ticks` (syscall 27) already gives the service its
  clock.
- **A static for the service's state.** `netd`'s state moved into a
  `user_runtime::Static`, a one-shot static cell like `Region` for any
  type: the DNS cache and per-client queries do not belong on the 16 KiB
  stack.

### UDP, and who uses it

- **Strict UDP:**
  - the header length must cover the header and fit the packet;
  - the checksum, computed over the pseudo-header, must hold unless it is
    zero (none sent);
  - the stack always sends a checksum.
- **Bounded ports:** datagrams are delivered only to bound ports (8
  slots: DHCP's 68 and one per lookup in progress). Anything else is
  dropped as not for us.
- **Clients do not get UDP in M21.** Only the service's own DHCP and DNS
  clients use it. They consume each datagram when it arrives, so the
  "receive queues" of the plan are the bound ports themselves; there is
  nothing to queue. A client-facing datagram service waits for a client
  that needs one; any datagram it carries must fit a 256-byte message.

### Broadcast and the unconfigured interface

- **A changeable configuration.** The stack's configuration can now
  change: `Stack::unconfigured(mac)` and `configure(Some((address,
  prefix)) | None)`. A change of address forgets the ARP cache.
- **Unconfigured,** the stack answers nothing (no ARP, no echo) and
  accepts only UDP sent to the limited broadcast address.
- **Configured,** it accepts what M20 did, plus UDP to the limited
  broadcast address (DHCP replies may come that way while rebinding).
  Echo requests to a broadcast address are not answered. Subnet-directed
  broadcast and multicast are still dropped.
- **Sending a broadcast** goes to the Ethernet broadcast address, from
  `0.0.0.0` while unconfigured.
- **DHCP asks for broadcast replies.** Its requests made without an
  address set the broadcast flag, so the server's replies reach an
  interface that cannot take unicast yet.

### DHCP (RFC 2131)

- **States:** `Init`, `Selecting`, `Requesting`, `Bound`, `Renewing`
  (unicast to the server at T1), and `Rebinding` (broadcast at T2). The
  address is given up at the lease's end, or on a NAK while renewing.
  - T1 and T2 default to 1/2 and 7/8 of the lease.
  - A server's T1 and T2 are used only if `T1 < T2 < lease`.
  - Leases are capped at a day.
- **Retransmission:**
  - `Selecting` and `Requesting` send 4 times, 1, 2, and 4 s apart, wait
    8 s for the last reply, then 2 s more, and start a new exchange with
    a new transaction ID;
  - `Renewing` and `Rebinding` resend after half the time left, and at
    least 2 s apart.
- **What is accepted:** only a server reply (op 2) that matches all of:
  - the current transaction ID, our hardware address, and the magic
    cookie;
  - options that are well formed, each at most once, ending in the end
    option;
  - the message type the state expects.

  An offer or ACK also needs:
  - a usable address and a server identifier;
  - a contiguous mask of /8 to /30, and a lease of at least 1 s;
  - a usable router and DNS server, when given.

  An ACK must be for the address offered. Everything else is counted
  `ignored`.
- **Renewing waits for ARP.** A renewal goes by unicast and may wait for
  ARP; `netd` keeps the message until it goes out.
- **Stop line:** no DHCPDECLINE, no address-conflict detection, no
  INFORM or RELEASE, no relay agents.

### DNS (RFC 1034, RFC 1035)

- **Queries:** one question (A, IN) with recursion desired, a random ID,
  and a random source port in 49152–65535, bound only while the query is
  in progress.
- **Sending:** sent to the DHCP lease's DNS server, which must be on the
  local network (there is no routing). It is resent after 1 s, at most 3
  times, never at or past the request's deadline, and then answered
  `TimedOut`.
- **Responses are checked in order:**
  1. over 512 bytes is `Oversized`;
  2. shorter than a header, not a response, another opcode, or a
     question count other than 1 is `Malformed`;
  3. another ID, another question, or a datagram that is not from the
     server's port 53 is *mismatched*: counted and ignored, and the query
     keeps waiting, so a spoofed or stale response cannot end it;
  4. the truncation flag is `Truncated` (there is no TCP fallback);
  5. `NXDOMAIN` is `NotFound`, and any other error code `ServerFailure`.
- **Answers:**
  - CNAMEs are followed from the question's name, at most 8 in a chain;
  - the first A record for the final name is the answer, and none is
    `NoAddress`;
  - at most 32 answer records;
  - TTLs above a day are capped, and one with the top bit set is 0.
- **Names in responses:**
  - labels of letters, digits, `-`, and `_`, at most 253 bytes;
  - a compression pointer must point before the start of the label run
    that holds it, so pointers only go backwards. Any loop, including a
    pointer to itself, is `Malformed`, and parsing always ends;
  - every offset and length is checked.
- **Names to look up:** letters, digits, and inner hyphens, labels of 1
  to 63 bytes, and at most 250 bytes in all (what fits one protocol
  message; DNS allows 253). Anything else is `BadRequest`, and no query
  is sent.
- **The cache:** 8 entries, kept for their TTL (a TTL of 0 is not
  cached), and the least recently used replaced. Names are compared
  without case, and a new DNS server empties the cache.

### The protocol: still version 1, extended

The new requests and statuses are additive, so existing clients and
messages are unchanged:
- **`CONFIG` (4):** the DHCP state, address and prefix, router, DNS and
  DHCP servers, the lease and its time left, and the DHCP and DNS
  counters.
- **`RESOLVE` (5):** a timeout of 1–1000 ticks and a name. The reply
  carries the address, the TTL, whether it came from the cache, and, for
  `BadResponse`, the problem: truncated, oversized, or malformed.
- **Statuses 8–12:** `NotConfigured`, `NotFound`, `ServerFailure`,
  `BadResponse`, and `NoAddress`.

A lookup in progress occupies its client like a ping: one request at a
time. A client that leaves cancels its lookup and frees its port. A
device failure, or losing the lease, answers lookups in progress
(`DeviceFailed`, `NotConfigured`). The new commands `net` (`CONFIG` and
`STATUS`) and `host` (`RESOLVE`) are clients through slot 3.

### The test peer

`netpeer`'s DHCP server leases `10.0.2.15/24`, with router and DNS server
`10.0.2.2`. The lease is set by `--lease`: 20 s in the `dns` case, so a
renewal happens during it, and 3600 s otherwise.

Its DNS server answers by name in `axiom.test`. Each malformed response
has its own name: `truncated`, `oversized`, `cyclic`, `mismatch` (another
ID first, then the right answer), `servfail`, `empty`, and `silent` (no
answer). Others get `NXDOMAIN`.

It checks every UDP datagram, DHCP message, and query the guest sends.
Its host tests run the guest's own DHCP client and DNS parser
(`net-stack`) against it.

### Tests

- **Host:**
  - `net-stack` (30): UDP, broadcast, and the unconfigured interface;
    DHCP's exchange, backoff, every refused reply, NAKs, renewal,
    rebinding, and expiry; DNS's queries, names, answers through
    compression, case, and CNAMEs, 26 refused responses by reason, the
    cache, the resolver's matching, retries, deadlines, and ports, and
    50,000 damaged responses;
  - `net-protocol` (7);
  - `netpeer` (11).
- **`dns` (QEMU, 21 checks):**
  - DHCP's lease in one exchange, and a renewal at T1;
  - every kind of DNS answer and refusal against the real servers;
  - a slow lookup not holding up another client's;
  - exact DHCP and DNS counters;
  - the peer's log of every query;
  - counts at baseline.
- **`netd`** waits for DHCP first.
- **`ping`** (interactive) also runs `net` and `host`.

## Consequences

- **What now exists:** the guest configures itself from the network and
  resolves names, and every parser of untrusted input involved is
  host-tested in isolation. M22 adds TCP to the same service.
- **Limits:**
  - one interface;
  - DNS servers must be on the local network (no routing, so the
    router from DHCP is recorded but not used); *since M26* (ADR 0030)
    they may be anywhere the router reaches;
  - A records only;
  - no TCP fallback for truncated answers;
  - 8 cache entries;
  - no client-facing UDP;
  - IDs and ports come from a seed of the MAC and the start time, which
    an attacker on the link could guess. That is acceptable on the
    hermetic test network, and is not a claim of spoofing resistance.
