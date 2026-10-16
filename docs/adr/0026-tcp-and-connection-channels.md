# ADR 0026: A TCP client, and a channel per connection

- Status: accepted (M22)
- Date: 2026-10-04

## Context

M22 adds a client-side TCP to the network service (`netd`, ADR 0024),
for M23's HTTP client and M24's TLS.

Version 1 of the service protocol carries one request at a time per
client, one reply each, in 256-byte messages, so a byte stream needs a
path of its own. The service waits on everything with one `wait_any` of 8
handles. There is no shared memory, no heap in user programs, and a
16 KiB user stack.

The acceptance asks for:
- exchanging more than a segment with a controlled server;
- a clean close;
- recovery from a lost packet;
- deterministic failures for bad sequence numbers, resets, timeouts, and
  full buffers.

## Decision

### TCP in `net-stack`, as a state machine

`net-stack::tcp` follows the shape of DHCP and DNS (ADR 0025). It writes
the next segment to send and takes parsed segments and `now`, so every
path runs on the host against a peer played byte by byte. Each
`Connection` is about 8.4 KiB, so it is opened in place, never moved.

- **Bounded:** 4 KiB send and receive buffers per connection; segments of
  at most the peer's MSS (536 if absent; ours is 1460); no window
  scaling.
- **Segments are untrusted:**
  - the header, data offset, checksum, flags, and options are checked;
  - a segment outside the receive window, or acknowledging unsent data,
    is dropped and answered with an ACK;
  - a RST counts only at exactly `RCV.NXT`, and any other in-window RST
    or SYN gets a challenge ACK (RFC 5961);
  - every drop is counted `invalid`.
- **In order only:** data before `RCV.NXT` is trimmed, a gap is dropped
  (and the expected byte asked for again), and data past the free space
  is cut. The advertised window is that free space, and an update is
  sent when reading reopens a window smaller than an MSS.
- **Retransmission:** one timer; on expiry it goes back to the oldest
  unacknowledged byte (SYN and FIN included).
  - Its timeout starts at 1 s and doubles to 8 s.
  - After 5 retransmissions in a row the connection ends `TimedOut`.
- **A closed window:** while data waits and the peer's window is zero, a
  one-byte probe goes out on the same timer, under the same bound, so a
  window that never opens ends `TimedOut` (about 31 s).
- **Closing:** a FIN after the queued data, and `TIME-WAIT` of 2 s (there
  is no listener for it to protect). A RST ends the connection (`Reset`,
  or `Refused` while opening).
- **Not here:**
  - listening;
  - simultaneous open;
  - congestion control beyond the backoff;
  - selective acknowledgement, timestamps, urgent data;
  - RSTs for segments to no connection (they are dropped).

The stack delivers segments only to bound TCP ports (4 slots) and sends
them with `send_ipv4`, resolved through ARP like everything else.

### A channel per connection (protocol version 1, extended)

- **`OPEN`** (operation 6) carries the destination, the port, a timeout,
  and exactly one handle: the service's end of a fresh channel the client
  created. The service waits for ARP, sends the SYN, and answers `OPEN`
  (`OpenReply`: the status, our port, and the peer's MSS):
  - once the connection is established;
  - or with why it is not: `Refused`, `TimedOut` (by the request's
    deadline), `Unreachable`, `NoRoute`, `Busy`, `NotConfigured`, or
    `DeviceFailed`.

  A failed open closes the channel. These additions keep version 1:
  operations 6 and 7 and statuses 13–14 are new, and no existing message
  changed. The only rule that changed is that `OPEN` alone carries a
  handle.
- **On the connection's channel** (`net_protocol::stream`):
  - the client sends `[DATA, bytes…]` (1–255 bytes) and `[SHUTDOWN]`
    (our FIN);
  - the service sends `[DATA, bytes…]` in order, then exactly one
    `[CLOSE, status]`, and closes its end.

  `CLOSE Ok` comes once the peer has closed and everything was delivered;
  the service then closes our side too. Otherwise the status says why
  (`Reset`, `TimedOut`, `DeviceFailed`, `NotConfigured`, `BadRequest`).
  The `CLOSE` waits for room in the client's queue, so the client always
  gets it, except when the device fails or the address is lost.
- **Cancellation:** a client that closes its end aborts the connection
  (a RST).
  - *Limit:* while the send buffer is full against a closed window, the
    service does not read the channel, so it cannot see it close; that
    connection ends when its probes time out.
- **`CONNECTIONS`** (operation 7) returns the TCP counters (opened,
  established, refused, reset, timed out, aborted, retransmissions,
  segments, invalid) and each connection's state, ports, and bytes. `net`
  prints them.

### Backpressure

Each direction is bounded by a buffer and a channel queue (4 messages):
- **Receiving:** data goes to the client only while its queue has room.
  When it is full, data stays in the receive buffer and the advertised
  window shrinks to zero, so the peer stops. A channel has no "room
  again" wake, so the service retries delivery every tick while blocked.
- **Sending:** the service reads the client's channel only while the send
  buffer has room for a full message. Beyond that the client's `send` is
  `Busy` (4 KiB of buffer plus 4 queued messages), and it retries after a
  tick: a deterministic error, not a hang.

### Bounds and the wait set

- `wait_any` takes 8 handles: the device, the connect endpoint, the
  clients, and the connection channels.
- **2 connections** at once (`MAX_CONNECTIONS`). A third `OPEN` is
  `Busy`.
- **4 clients** (down from 6; ADR 0024's limit is amended).
- `netd`'s state (32 KiB with the connections) is one static, built
  constant and filled in place at start. Building it by value would put
  it on the 16 KiB stack. Its initializer is not all zeros, so it lands in
  `.data`: the program's file is 32 KiB larger, and it loads in 22 pages
  of the 48 allowed.

### Programs and the test peer

- **`nc <host> <port> [text]`:** resolves a name if needed, opens a
  connection, sends the text and a newline, shuts its side down, and
  prints what comes back until `CLOSE`.
- **Clients must expect `Busy` on their first `OPEN`.** A client that
  sends `OPEN` right after its connect request can find its channel's
  other end still in the connect endpoint's queue. The transfer rules
  (invariant X5) then refuse to send an endpoint to it, and the send is
  `Busy` until `netd` takes the connect message. `nc` retries such a
  request for up to 100 ticks. CI found this race: `nc` with an address
  (no lookup first) failed once.
- **`netpeer`'s TCP endpoint** (`tools/netpeer/src/tcp.rs`) accepts the
  guest on scripted ports:

  | Port | Behavior |
  |---|---|
  | 7 | echo |
  | 19 | 10,000 bytes within the guest's window |
  | 2000 | echo that drops the first data segment once |
  | 2001 | RST on data |
  | 2002 | silent |
  | 2003 | four invalid segments, then a valid answer |
  | 2004 | zero window; probes refused |
  | others | refused |

  It respects the guest's window, never retransmits, and checks every
  segment. Data the guest sent before a RST reached it arrives after the
  connection is gone; that is logged as late data, not as an error. Its host tests run the guest's own `tcp::Connection` against
  it.

  *Amended in M25:* a window update that never left the guest stalled
  HTTPS downloads in interactive sessions. When the ARP entry expired
  (after 60 s) just as the update was sent, `netd` dropped it, and
  nothing sent it again: an ACK has no retransmission timer, and
  `netpeer` did not probe. Now `netd` tells TCP when a segment did not
  go out (`Connection::not_sent`), and the ACK is due again. `netpeer`
  also probes a closed guest window every second (RFC 9293 3.8.6.1),
  with an empty segment one below the window.

### Tests

- **Host:**
  - `net-stack` (13 TCP tests, and 1 of the stack's TCP delivery; 44 in
    all): parsing, the handshake and
    MSS, sending within the window, in-order receiving and the window,
    retransmission with backoff and its bound, SYN timeouts and refusals,
    every invalid segment, active, passive, and simultaneous closes,
    abort, wraparound, persist probes, and 20,000 damaged segments;
  - `net-protocol` (8);
  - `netpeer` (16).
- **`tcp` (QEMU, 20 checks):**
  - 3,000 bytes echoed exactly and a clean close;
  - a dropped segment retransmitted once;
  - an unread 10,000-byte transfer held at exactly 4 × 255 + 4,096 bytes,
    then read whole and in order;
  - a zero window making the 21st send `Busy`;
  - refused, silent (`TimedOut` by the deadline), and reset ports;
  - four invalid segments counted while the connection continues;
  - two connections at once and a third `Busy`, then aborted by
    closing;
  - every count at baseline.

  The harness checks the peer's log for every connection.
- **`ping`** (interactive) runs `nc` against the echo port and a refused
  port.

## Consequences

- **What now exists:** byte streams to on-link servers, through a
  user-space TCP. Every parser and timer is host-tested, and the kernel
  did not change. M23's HTTP client can stream a body over a connection
  channel.
- **Limits:**
  - 2 connections and 4 clients;
  - 4 KiB buffers, so the throughput is low (several copies per byte and
    per-tick polling);
  - no routing, so servers must be on the local network (until M26,
    ADR 0030);
  - client-side only;
  - while backpressured, a client cancelling a connection blocked on a
    closed window is noticed only when it times out.
