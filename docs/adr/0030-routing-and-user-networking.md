# ADR 0030: Routing, and QEMU's user networking for the real Internet

- Status: accepted (M26); amends ADR 0023 and ADR 0024
- Date: 2026-10-16

## Context

Until M26 the guest reached only `netpeer`:
- **The link:** every network session, including `run-qemu.sh --net`,
  used QEMU's `dgram` netdev to `tools/netpeer` on the loopback interface
  (ADR 0023).
- **No routing:** `net-stack` sent only to other hosts on the local
  network, and everything else failed `NoRoute` before a frame went out
  (ADR 0024). DHCP's lease already carried a router, which `net` showed
  and nothing used.

M26 lets the guest reach the Internet, and keeps every test hermetic.

## Decision

### One default route, in `net-stack`

`Config::next_hop` decides where a packet goes first (RFC 1122 3.3.1):
- another host on the local network: the host itself, as before;
- any other unicast address: the router, which comes from DHCP's lease
  (`Interface::router`, set by `Stack::configure`);
- no route (`NoRoute`, nothing sent):
  - our own address, the network's own and broadcast addresses;
  - addresses never sent to: `0.0.0.0/8`, loopback (`127/8`), multicast
    and reserved (`224/3`, which includes the limited broadcast);
  - an off-link address when there is no router, or the router is not
    itself another host on the local network (RFC 2131 says it must be).

Everything that sends goes through it: `Stack::resolve` asks ARP for the
next hop, not the destination. So ARP never asks for an off-link address;
the router's one entry serves every off-link destination. `netd` refuses
an `OPEN` with no route the same way (`next_hop`). Losing the lease takes
the router away with the address.

Not here:
- a routing table, several interfaces, or several routers;
- ICMP redirects or errors: a router's "destination unreachable" is
  dropped as `Unsupported`, so a ping to a host nobody routes to times
  out;
- a check that off-link packets arrive from the router's MAC (any frame
  for our address is taken, as before).

The programs say `no route` (no longer "not on the local network"); `ping`
reaches off-link addresses.

### The hermetic network: `netpeer` as the router (amends ADR 0023)

`netpeer` (`10.0.2.2`) was already the lease's router. It now plays one
host behind it, `192.0.2.80` (TEST-NET-1, RFC 5737), and checks that the
guest routes:
- **The far host** answers ping, DNS (the same zone, plus
  `far.axiom.test`), and TCP on the same scripted ports (HTTP included),
  from its own address, through the router's MAC.
- **What the router checks:**
  - every IPv4 frame from the guest goes to the router's MAC, except the
    limited broadcast (DHCP);
  - an on-link address other than the peer's never reaches the router;
  - the guest never asks ARP for an off-link address.

  Each failure logs `bad …`, which fails the case.
- **Anything else off-link** is dropped and logged (`router: nothing at
  A, dropped`), as by a router without a route.
- **`--dns`** names another DNS server in the lease: the `route` case
  gives the far host, so lookups go through the router too.

The `route` QEMU case (15 checks) shows it. The other cases keep their
peer lines: the peer's own log lines are unchanged, and the far host's
add its address.

### The real Internet: `run-qemu.sh --internet`

```text
-netdev user,id=net0,ipv6=off
-device virtio-net-pci,netdev=net0,disable-legacy=on,romfile=,mac=52:54:00:12:34:56
```

QEMU's user networking (slirp), for interactive sessions only:
- **Its DHCP server** leases `10.0.2.15/24` for a day, with router
  `10.0.2.2` and DNS server `10.0.2.3`, the layout `netpeer` copies.
  Its DNS server forwards to the host's resolver.
- **What it forwards:** outbound TCP and UDP, through the host's own
  sockets (so the host's firewall and proxies apply); ICMP echo through
  unprivileged ICMP sockets, where the host allows them (macOS does;
  Linux only for groups in `net.ipv4.ping_group_range`). Its replies
  come with TTL 255, since slirp answers itself.
- **What it does not:** nothing reaches the guest from outside (no
  `hostfwd`); IPv6 is off, since the guest has none.
- **No test uses it.** CI and `tools/test-serial.sh` stay on the
  hermetic network, so no check depends on the Internet. It is the M26
  smoke test.

### What the real network showed

The smoke test on 2026-10-16 (macOS, QEMU 11.1):
- DHCP and DNS through slirp worked unchanged: CNAME chains
  (`www.github.com`, `www.microsoft.com`), `NXDOMAIN`, and a name with
  only IPv6 addresses (`no IPv4 address`). No answer over 512 bytes or
  truncated was met.
- `ping 1.1.1.1`, `fetch http://example.com` (printed and saved), and
  google.com's redirect (reported) worked.
- **Public HTTPS is refused, cleanly, by the chain bound:** every site
  tried (example.com, www.google.com, github.com, cloudflare.com,
  www.wikipedia.org, letsencrypt.org) sends 3 or 4 certificates, more
  than ADR 0029's two, so `fetch` refuses them (`the server sent no
  certificate, or too many`) before the issuer is checked. M27 decides
  the chain bounds.

## Rejected

- **A routing table:** one interface and one router need none.
- **A TAP or bridged network:** needs root and host configuration.
- **slirp in the tests:** it needs the Internet and cannot be scripted
  or checked frame by frame (as ADR 0023 found for TCP).
- **`netpeer` forwarding to the Internet:** that is a NAT, which slirp
  already is.

## Consequences

- **What now exists:** the guest's programs reach any IPv4 host the
  host can, outbound, with `--internet`; the hermetic tests show that
  off-link traffic goes through the router.
- **Limits:**
  - one default route; no ICMP errors, so unreachable hosts time out;
  - the stack's other limits stay (ADR 0024–0026): IPv4 only, no
    fragments, a 4 KiB window without scaling, 2 connections, DNS over
    UDP only;
  - public HTTPS waits for M27.
