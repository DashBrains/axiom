# ADR 0023: The test network topology for M19–M24

- Status: accepted (M19); M20–M24 extend it; amended in M26 (ADR 0030)
- Date: 2026-10-03

## Context

The network milestones need hermetic, deterministic peers:
- raw frames (M19);
- ARP and ICMP (M20);
- DHCP and DNS, including malformed responses (M21);
- TCP with an injected loss (M22);
- HTTP (M23);
- TLS with good and bad certificates (M24).

Every piece must run the same way on macOS (QEMU 11.1) and in the Linux
CI container (QEMU 8.2), without root and without the public Internet.
The candidates the plan named were QEMU user networking (slirp) with
forwards to host servers, and a socket netdev to a peer.

## Decision

### The link: QEMU's `dgram` netdev to a host peer

```text
-netdev dgram,id=net0,local.type=inet,local.host=127.0.0.1,local.port=47201,
        remote.type=inet,remote.host=127.0.0.1,remote.port=47202
-device virtio-net-pci,netdev=net0,disable-legacy=on,romfile=,mac=52:54:00:12:34:56
```

- **One datagram per frame:** each Ethernet frame travels as one UDP
  datagram on the loopback interface, so a host process is the guest's
  only neighbor. No root, no TAP, no host network.
- **Availability:** `dgram` exists in QEMU 7.2 and later, so in both
  versions used.
- **`romfile=`:** removes the NIC's option ROM, so the firmware never tries
  network boot, and the disk boots first.
  - *Amended in M20:* firmware with a built-in VirtIO network driver
    (Ubuntu's OVMF, in the CI container) still starts its IPv6 stack on
    some boots, and sends one or two IPv6 neighbor solicitations before
    the kernel resets the device. OVMF's fw_cfg switches that turn off PXE
    did not stop them.
  - The kernel sends nothing until it has reset the device, and the link
    keeps frames in order. So `netpeer` treats foreign frames that arrive
    before the guest's first frame as the firmware's: it logs them as
    `before the guest: …` and does not count them as `other`.
- **Fixed addresses:** the guest's MAC is `52:54:00:12:34:56`, and the
  peer's is `02:00:00:00:00:01` (locally administered).
- **Ports:** UDP 47201 (QEMU) and 47202 (peer), fixed per run. The
  container has its own network namespace, so local and container runs do
  not collide.

### The peer: `tools/netpeer`

`tools/netpeer` is a host tool in the workspace (host-tested). The harness
builds it, starts it before QEMU, gives it the case's time limit, and
reads its log afterwards.
- **M19 protocol:** frames with the IEEE local-experimental EtherType
  0x88B5:
  - echo (MACs swapped, a leading `E` marked `e`);
  - burst `count` frames of `size` bytes;
  - quit.

  Anything else is logged as `other`, and the `net` case fails if the guest
  sends any.
- **Logging:** every action is one line, so the harness can check the
  peer's side too.

### M20–M24: what each milestone adds

- **M20 (Ethernet, ARP, IPv4, ICMP):** `netpeer` answers ARP for a fixed
  peer address and echo requests, and can send malformed frames (bad
  checksums, fragments, oversized lengths) on command. The guest uses
  static addresses: `10.0.2.15/24`, with the peer at `10.0.2.2`.
- **M21 (UDP, DHCP, DNS):** `netpeer` also runs a DHCP server (one lease
  for the guest's MAC) and a DNS server for a fixed test zone, including
  the malformed responses M21 must reject (mismatched IDs, truncation,
  compression loops, oversized records). Neither the host's resolver nor
  slirp's DNS is used.
  *Done in M21* (`tools/netpeer/src/services.rs`, ADR 0025): the lease's
  length is set per case (`--lease`), and each malformed response has its
  own name in `axiom.test`.
- **M22 (TCP):** `netpeer` grows a minimal TCP endpoint for the test
  conversations: handshake, data larger than one segment, FIN and RST. It
  can drop a chosen segment, so retransmission is tested deterministically.
  *Rejected: slirp for TCP.* It cannot inject loss, and its DNS forwards
  to the host's resolver.
  *Done in M22* (`tools/netpeer/src/tcp.rs`, ADR 0026): one scripted
  behavior per port (echo, bulk, a dropped segment, reset, silence,
  invalid segments, a zero window, refusal).
- **M23 (HTTP) and M24 (TLS):** decided at M22's revision, between two
  options; both are hermetic:
  - extending `netpeer`'s TCP endpoint to serve fixed HTTP responses and
    terminate TLS with repository-owned test certificates;
  - running the guest on slirp with `restrict=on` and `guestfwd` to
    repository-owned host servers, with static addressing and no DNS.
  *Decided after M22:* extend `netpeer`. It keeps one hermetic peer that
  checks every guest frame, scripts each malformed response by path or
  port as it already does for DNS and TCP, and can be tested on the host
  against the guest's own clients. slirp's forwarding would split the
  test network in two and give up those checks. M23 adds an HTTP server
  on a new port. *Done in M23* (`tools/netpeer/src/http.rs`, ADR 0027):
  port 80, one behavior per path. M24 adds TLS with a host-side TLS
  library, reviewed like any dependency, and repository-owned test
  certificates. (After M23, TLS moved to M25: M24 now adds wall-clock
  time and entropy.)

### M26: a router, and the real Internet beside the tests

*Amended in M26* (ADR 0030): `netpeer` is also the guest's router, with
one host behind it (`192.0.2.80`) answering ping, DNS, and TCP, and it
checks that the guest routes (every frame to the router's MAC, no ARP
for off-link addresses, nothing on-link sent to the router). The real
Internet is reached only interactively, through slirp
(`run-qemu.sh --internet`); the tests stay on this network.

### Determinism

- Every case's peer behavior is scripted by the guest's own frames.
- Timeouts are generous and in ticks (the guest) or seconds (the peer's
  limit).
- Nothing depends on the host's network configuration beyond the
  loopback interface.

## Consequences

- **What M19 delivers:** the transport M19 tests, and a peer that later
  milestones extend in Rust, with host tests.
- **The cost:** the peer must implement every protocol the tests need on
  the far side, including TCP in M22. That is the price of malformed and
  lossy behavior on demand.
- **Shared ports:** two runs on the same host and network namespace at
  once would contend for the fixed ports.
