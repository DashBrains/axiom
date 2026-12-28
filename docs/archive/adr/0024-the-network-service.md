# ADR 0024: The network service and its protocol

- Status: accepted (M20)
- Date: 2026-10-03

## Context

After M17, the stack was placed in user space: the VirtIO network driver
stays in the kernel (ADR 0022), and everything from Ethernet up runs in a
network service holding the kernel's frame handle. M20 builds the first
layers (Ethernet II, ARP, IPv4, ICMP echo) and a `ping` client.

Questions this milestone had to settle:
- how the service starts, holding the device;
- how programs reach it: a second grant slot, or a broker behind the one
  connect endpoint;
- the service protocol, with its failure semantics;
- how a service with no heap keeps time and bounded tables;
- what happens when the device fails;
- what M19's frame interface costs a long-lived service.

## Decision

### Where the code lives

- **`system/networking/stack` (`net-stack`):** the protocol layers.
  - Host-tested, `no_std`, and allocation-free: fixed tables and one
    transmit buffer.
  - Time comes from the caller as ticks, and frames go out through a
    `Link` trait (the device in `netd`, a capture in tests).
- **`protocols/network` (`net-protocol`):** the client protocol: message
  encoding, statuses, counters, and IPv4 address text. `netd` and `ping`
  share it, and the kernel uses it only in its test case.
- **`system/networking/netd` (`user-netd`):** the service program.
- **`system/utilities/ping` (`user-ping`):** the client.

### Starting and reaching the service

- **Boot services become a table** (`process::services::Service`): the
  counting service (`wcd`), then the network service (`netd`).
  - The kernel shell starts each one whose needs are met. `netd` needs a
    bound NIC, so images without one start only `wcd`, and their output
    is unchanged.
  - `netd`'s grants are its end of the connect channel (slot 0) and the
    `NetDevice` handle (slot 1) with `READ` and `WRITE`. It has no
    `DUPLICATE`, so the service cannot pass the device on.
- **A second slot, not a broker.** `abi::process::NETWORK_SLOT` is 3.
  - `usermode` grants the network service's connect endpoint there
    (`WRITE` and `DUPLICATE`), and `sh` passes it on, just like slot 2.
  - Grants are positional, so slot 3 is passed only after slot 2. Both
    services start together, so in practice both are present or neither
    is.
  - Each service is reached by its own capability. A program, or a shell,
    can hold the counting service without the network.
  - *Rejected for now: a broker* behind one connect endpoint, which names
    the service in its connect request. It costs a third process and
    gives every holder every service. Revisit it when a third service
    appears or the 4 grant slots run out.

### The protocol (version 1)

`net-protocol` documents the encoding. Its failure semantics:
- **Connecting:** as with `wcd` (ADR 0021), `[1, CONNECT]` and one channel
  end go to the connect endpoint. A refused connection is closed
  (`PeerClosed`). There are at most 6 clients: `wait_any`'s 8 handles,
  less the device and the connect endpoint. *Amended in M22* (ADR 0026):
  4 clients, since two handles now go to TCP connections' channels.
- **One request at a time per client.** A client with a request in
  progress (a ping waiting for ARP or its reply) leaves the service's wait
  set until it is answered. Its further requests wait in its channel's
  queue (4 messages), and then its `send` is `Busy`.
- **Exactly one reply per request,** starting `[1, op, status]`:
  - malformed requests, and requests carrying handles (which are closed),
    get `BadRequest`;
  - other versions get `Unsupported`;
  - after a refusal the client is still served.
- **Requests:**
  - `STATUS` returns the configuration, the device state, the counters
    (frames, ARP, echo, and drops by reason), and the ARP cache;
  - `PING` takes an address, a sequence number, a timeout of 1–1000
    ticks, and up to 192 data bytes. It is answered `Ok` (TTL, round trip,
    data match), `TimedOut`, `Unreachable` (no ARP answer), `NoRoute` (not
    another host on the local network; nothing is sent), `Busy` (every ARP
    entry is being resolved), or `DeviceFailed`.
- **Cancellation and peer death:**
  - a client that closes its channel cancels its request, and is dropped
    when its reply cannot be delivered;
  - a client whose reply queue is full (it does not read) is disconnected;
  - if the service ends, its channels close and clients see `PeerClosed`.

### The stack

- **Ethernet:** accepts only frames for our MAC or the broadcast address.
  ARP and IPv4 are dispatched; other EtherTypes are dropped as
  `Unsupported`.
- **ARP (RFC 826):**
  - 8 entries: reachable for 60 s, incomplete (retried every 0.5 s, 3
    requests), or failed (remembered for 1 s, so waiters learn of it);
  - lookups of an address being resolved are coalesced into one request
    series;
  - eviction takes the least recently used entry that has no waiters;
  - a request for our address creates or refreshes its sender's entry,
    and any other ARP message only refreshes one, so unsolicited replies
    cannot fill the cache;
  - senders with a group or zero MAC, or an address off the network or
    our own, are `Malformed`.
- **IPv4:** checked in a fixed order: room (`Truncated`), version and
  header length (`Malformed`), header checksum (`Checksum`), total length
  (`Malformed` if under the header, `Length` if beyond the frame), the
  reserved flag, destination (`NotForUs`), fragments (`Fragment`: all
  dropped), source (`Malformed`), protocol (`Unsupported`).
  - Options are skipped, and link padding is ignored.
  - Everything sent has TTL 64 and "don't fragment".
- **ICMP:** echo request and reply only. A request is answered to the
  frame's sender without an ARP lookup.
- **No routing:** only other hosts on the local network can be pinged,
  and not our own address (there is no loopback).
  *Amended in M26* (ADR 0030): off-link addresses go to DHCP's router;
  `NoRoute` is left for addresses that are not hosts, and for off-link
  ones without a router.
- **Static address:** `10.0.2.15/24`, a constant in `netd`. M21's DHCP
  replaces it.

### Time

`ticks` (syscall 27) returns the timer ticks since boot. The service needs
its own deadlines: ARP retries and expiry, and ping timeouts. Timeouts
passed to the kernel stay relative; the syscall only lets a program
measure time.

### The device

- **Waiting:** `netd` waits on the device beside its channels, with a
  timeout at the next deadline. M19's polling wakes it every tick while it
  waits on the device; that is the cost of having no interrupts.
- **Transmit:** a `Busy` send is retried up to 4 times, a tick apart, then
  counted as failed. There is no way to wait for transmit room.
- **A failed device** (`Io`):
  - every ping in progress, and every new one, gets `DeviceFailed`;
  - the device leaves the wait set, where a failed device is always
    ready, and is probed every second instead, so the service does not
    spin;
  - nothing resets the device: only test kernels re-initialize it. A
    device that fails in a normal image stays failed until reboot.

  Recovery is policy, which belongs to a future supervisor (ARCHITECTURE
  §12); the service already recovers when the device works again.

### Tests

- **Host:**
  - `net-stack` (11): checksum vectors; ARP answers, resolution,
    coalescing, retries, failure, expiry, eviction, and refreshes; exact
    echo replies, with padding and at full size; 28 malformed frames each
    dropped for its one defect, with nothing sent or learned; no-route
    addresses; refused sends; 20,000 randomly damaged frames.
  - `net-protocol` (5): every message round-trips, every malformed one is
    refused, and address text parses strictly.
  - `netpeer` (8): ARP, echo, the commands, the malformed frames, and
    firmware frames before the guest's first (ADR 0023, amended).
- **`netd` (QEMU, 29 checks):**
  - the service is started with the device and driven from ring 3;
  - against `netpeer` (now `10.0.2.2`, answering ARP and echo, and running
    commands carried in echo data): ARP resolution, caching, and failure;
  - no-route addresses, timeouts, and the peer's own ARP and echo
    requests answered;
  - 14 malformed frames from the peer, each dropped by its exact reason
    and none answered;
  - refused requests;
  - concurrent clients, the 7th refused, a client that leaves and one
    that does not read;
  - an injected device failure reported without spinning (at most 2
    switch-ins in 20 ticks, against at least 10 while polling), then
    recovery;
  - every count back at baseline.

  The harness also checks the peer's log: each ARP request, the replies,
  and no bad, unexpected, or foreign frame from the guest.
- **`ping` (QEMU, interactive):** `ping` through `sh` (slot 3) gets 3
  replies; an unreachable host, a no-route address, and bad arguments are
  refused; the kernel's object counts are identical before and after.

## Consequences

- **What now exists:** the stack runs in an isolated user process.
  Programs reach it only through a granted channel, and the kernel's
  network exposure is still raw frames. M21 adds UDP, DHCP, and DNS to
  the same service and protocol.
- **Limits:**
  - one interface with a static address;
  - no routing, loopback, IPv4 broadcast, or fragments;
  - 8 ARP entries, 6 clients, one request per client;
  - pings carry at most 192 data bytes;
  - the service polls the device every tick while it waits.
- **Kernel ABI:** syscall 27 and `NETWORK_SLOT` 3 are new. The service
  protocol is versioned separately (`net-protocol` version 1).
