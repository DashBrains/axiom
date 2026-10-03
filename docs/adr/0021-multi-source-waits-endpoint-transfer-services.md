# ADR 0021: Waiting on several channels, endpoint transfer, and boot services

- Status: accepted (M18)
- Date: 2026-10-02

## Context

M17 gave Axiom channels and a first service (ADR 0020). It also showed
what a long-lived service lacks:
- **One wait at a time:** a receiver blocks on one endpoint, so a service
  serves one channel.
- **No endpoint transfer:** endpoints cannot travel in messages, because
  an endpoint queued in its own peer, or in a longer cycle of queues,
  would keep itself alive. So a client cannot get a channel of its own.
- **No way in:** an unrelated program cannot reach a running service.
  Grants at `spawn` were the only path.

The post-M17 revision decided that the network stack will be such a
service (M20–M22), so it must serve many clients and, from M19, wait on a
device as well.

## Decision

### `wait_any` (syscall 23)

`wait_any(handles, count, timeout)` blocks until one of `count`
endpoints is *ready* and returns its index.
- **Ready** means a message is queued, or the peer is gone.
- **Set size:** 1 to `MAX_WAIT` (8) endpoints, given as `u32` handles,
  each holding `READ`.
- **It takes nothing:** the caller then calls `receive`.
- **Timeout:** relative, in timer ticks. `FOREVER` (`u64::MAX`) means none,
  and 0 polls. When it passes, the call returns the new error `TimedOut`
  (19). *Relative,* because user programs cannot read the tick count;
  *a timeout at all,* because the network service will need timers
  (ARP, retransmission).
- **How it waits:**
  - It registers the thread's slot on every endpoint in the set and
    blocks on `Block::Message { deadline }`. The scheduler wakes the thread
    on its wake flag (X3) or at the deadline; it never takes `OBJECTS`.
  - Each pass re-checks every handle (slot, generation, kind, `READ`)
    before it waits, and once it returns, the slot is removed from every
    endpoint in the set.
  - `receive` uses the same block, with no deadline.
- **Design for M19:** the set holds handles, and only channel endpoints are
  accepted today (`WrongKind` otherwise). M19's frame handle can join the
  set by being ready under the same two conditions.

### Endpoint transfer, without cycles

An endpoint `W` may be sent into destination `D`'s queue (`D` is the peer
of the sending endpoint) only if all three hold:
1. `W` is not `D` (`InvalidArgument`);
2. `W`'s own queue holds no endpoints (`Busy`);
3. `D` is in no queue (`Busy`), when the message carries endpoints.
   Messages without endpoints are not affected.

Each endpoint counts the endpoints its queue holds (`holds`) and the
queued messages that carry it (`queued_in`). The counts change on send,
on receive, and when a destroyed endpoint drains its queue.

**Why no cycle can form.** Draw an edge `D -> W` whenever `D`'s queue
holds `W`; only these edges are references between endpoints (peer links
are not).
- An edge is added only when `W` has no outgoing edges (rule 2), and is
  never a self-loop (rule 1).
- A cycle through the new edge would need a path from `W` back to `D`, and
  `W` has none.
- Edges are otherwise only removed, so the graph stays acyclic, and
  reference counting reclaims every endpoint no handle can reach.
- No other transferable kind holds references: console, file, and
  directory handles do not, and `Process` handles have no `DUPLICATE`.

**Why nesting stays one level deep.**
- An endpoint in a queue holds no endpoints when it enters (rule 2), and
  cannot gain any while it is there (rule 3).
- An endpoint that holds endpoints cannot be sent (rule 2).
- So destroying an endpoint releases at most 16 queued handles, and each
  endpoint among them releases only non-endpoint handles.
- The release batch grows to cover a process, a child process, an
  endpoint, and an endpoint queued in it:
  `2 x 16 + 8 + 2 x 16 = 72` entries.

*Rejected: general cycle collection, or draining an endpoint when it loses
its last handle.* The first is a garbage collector in the kernel. The
second is wrong for an endpoint in transit, which regains a handle when it
is received.

**Transfer semantics are unchanged from ADR 0020:** copy, with
`DUPLICATE` and only the rights held.

### Reaching a long-lived service: boot services and `SERVICES_SLOT`

- **Start:** when the kernel shell starts, it starts the boot service,
  `/bin/wcd`. The kernel creates a channel, gives the service one end
  (`READ` and `WRITE`), and keeps the other: the **connect endpoint**.
- **Reach:** `usermode` grants the connect endpoint in a new conventional
  slot, `abi::process::SERVICES_SLOT` (2), with `WRITE` and `DUPLICATE`.
  `sh` passes it on in the same slot. This amends ADR 0015's slots 0 and 1
  with slot 2.
- **Connect:** a client creates a channel, sends one end to the connect
  endpoint as a *connect* request (`[1, 2]` plus the endpoint), and is
  served on its own end. Many processes may hold the connect endpoint; only
  the service receives on its peer.
- **End:** the kernel shell polls the service. One that has ended is
  reported (`services: wcd ended: …`) and closed. Its endpoints die with
  it, so clients see `PeerClosed`, not silence. Nothing restarts it.
- **Images:** kernel-test images do not run the kernel shell, so they start
  no service unless a test does (`services::start`, `services::stop`).
  Their exact baselines (every ring-0 stack free, no process) are kept.
- *Rejected: a naming or discovery service.* It is out of scope (BUILD_SPEC
  "Stop before"). One slot for one service is enough until M20 adds the
  network service; that milestone decides between a second slot and a
  broker behind the connect endpoint.

### The multi-client service

`wcd` now waits on its slot-0 endpoint and up to 7 client channels
together.
- **Slot 0:** it accepts connect requests, and also count requests directly
  (M17's mode, for a parent that starts its own `wcd`).
- **Connection limit:** a connection past the limit, or one that does not
  carry exactly one endpoint, is refused by closing it. The client sees
  `PeerClosed`.
- **Slow clients:** a client whose replies fail (`Busy`, because it stopped
  reading, or `PeerClosed`) is disconnected, so no client can stall the
  others. Every received handle is closed once answered.
- **Ending:** it exits 0 once slot 0's peer is gone and no client is
  connected. A boot service's slot-0 peer is the kernel's, so it runs
  until it is stopped.
- **`wc`:** it connects through slot 2 when it has it. It starts its own
  `wcd` only if it has no slot 2, or if no service answers there
  (`PeerClosed`).

### ABI (rule 9)

- **Syscall:** `WAIT_ANY` (23).
- **Error:** `TimedOut` (19).
- **Constants:** `channel::MAX_WAIT` (8) and `channel::FOREVER`.
- **Conventions:** `process::SERVICES_SLOT` (2).
- **`send`'s refusals** for endpoints, as above.

### Tests

**`services` (QEMU, 42 checks, through proxies):**
- **`wait_any`:**
  - readiness by a message or by a peer's death;
  - nothing taken;
  - polling and timeouts;
  - refused sets: empty, too large, outside the window, wrong kind,
    without `READ`, stale handles;
  - a blocked waiter off the CPU until another process sends;
  - waking on a peer's death.
- **Transfer:**
  - a received endpoint works, with only the rights sent;
  - every rule's refusal, including the two-endpoint cycle;
  - the counts the rules read coming back down (after a receive, and when
    a queue is destroyed);
  - an allowed structure of queued endpoints destroyed when no handle
    reaches it;
  - a release chain two levels deep (a file in an endpoint in an endpoint)
    freed with its process.
- **The boot service:**
  - two concurrent clients;
  - a client killed mid-request;
  - a client that stops reading (disconnected after its 4 replies);
  - the connection limit;
  - `wc` run as `usermode` runs it with exactly one free ring-0 stack:
    it succeeds only through the running service;
  - stopping the service wakes its blocked client with `PeerClosed`.
- Counts are back at baseline.

**Other cases:** `ipc` now expects `InvalidArgument` for an endpoint sent
into its own queue. `service` (interactive) runs `wc` through `sh` against
the boot service. `shell`, `userland`, and `service` expect the service's
process and connect endpoint in `objects`, and its address space in `mem`.

## Consequences

- **What a service can now do:**
  - wait on several clients and time out;
  - give each client its own channel;
  - be reached by programs it never met;
  - survive clients that die or stop reading.

  This is what M19–M22 build the network service on.
- **Limits:**
  - one boot service, started by the kernel shell and not supervised or
    restarted;
  - at most 8 endpoints per wait (a service serves 7 clients at once);
  - the transfer rules make some patterns `Busy` that would be safe
    (passing an endpoint that holds endpoints, sending endpoints to one in
    transit);
  - still no shared memory or rings;
  - the VFS, FAT32, and the drivers remain kernel-resident.
