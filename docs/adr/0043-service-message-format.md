# ADR 0043. Service message format

Status **accepted**, 2026-12-28.

## Decision and scope

Native channel services define each message once in Rust. Declarative
macros in `protocols/wire` generate bounded encoders and strict decoders.
The crate has no dependencies or unsafe code. The network and
counting services use version 2.0 of their protocols. Each also publishes
its assigned numbers and golden vectors.

A protocol declares the maximum message size and handle count of its
transport. Both current protocols use the channel envelope of 256 bytes
and four handles. Kernel records, shared-memory rings, and foreign ABI
layouts have separate owners. The kernel controls sender attribution.
Request ids and protocol numbers confer no authority.

## Wire layout

Integers have fixed width and use little-endian order. Signed fields use
two's complement. Messages have no padding or alignment.

| Role | Header | Body |
| --- | --- | --- |
| Request | Nonzero `u16` id, `u8` operation 0 to 127 | As assigned by the operation. Operation 0 is HELLO. |
| Reply | The request id, the operation plus 128, and a `u8` outcome | The success fields, or any fields the operation defines for that failure. |
| Event | Zero `u16` id, `u8` event 129 to 255 | As assigned by the event. Neither current protocol sends events. |

A client matches both the id and operation. It chooses ids from 1 to
0x7FFF and holds each id until the reply arrives or it closes the
channel. It discards replies to abandoned requests and closes their
handles. If every id is in use, it reconnects. Services copy every
nonzero id, including the range reserved for kernel-originated calls,
without checking its range or looking for duplicates. Since ABI 1.6 the kernel uses
0x8000 through 0xFFFF for `channel_call`. It restores the client's
original ID on delivery. An ID does not make a request safe to repeat.
[Handles and messages](0046-handles-and-messages.md#channel_call)

### Connecting

A HELLO request sends the new channel's far endpoint as its only handle.
Its body is the protocol number as a `u16`, the major as a `u8`, and the
minor as a `u8`. The shared registry assigns 1 to networking, 2 to
counting, 3 to control of a service, 4 to the service directory
([ADR 0052](0052-service-lifecycle.md)), 5 to events, and 6 to audit
([ADR 0053](0053-event-log-and-audit.md)). The compiler rejects duplicates in the registry. Values from
0x8000 are reserved for external protocols.

The connect endpoint is only for HELLO. The service sends the reply on
the new channel with zero handles. The reply carries the service's
protocol, major, and highest minor as fields after its outcome. It uses
outcome 0 to accept, 4 if full, and 7 for another protocol, another
major, a minor above its own, or a channel too small for the service's
largest reply. If the refusal cannot fit, the service closes the channel.
An accepted connection uses the minor the client proposed. The service
sends only events and outcomes of
that minor version. Any nonzero outcome is a refusal, including a
number the client has never seen. The service closes the new endpoint
after a refusal without starting work. If the channel closes and no answer
to HELLO was queued, the client reports that the service is gone.

Clients may queue requests before the reply. They wait for acceptance
before transferring another endpoint, so the kernel can first remove
the HELLO endpoint from the connect queue. A channel handed over by an
operation inherits that connection's protocol and version. It does not
negotiate again.

### Fields and handles

| Field | Encoding |
| --- | --- |
| Integers | One, two, four, or eight bytes. |
| Boolean | One byte, either 0 or 1. |
| Closed enum or tagged variant | One assigned byte, followed by any fields of the variant. |
| Flags | One, two, or four bytes. Only assigned bits are valid. |
| Fixed bytes | The specified number of bytes. |
| Bounded list, text, or bytes | Count or length followed by entries, UTF-8, or bytes. The count or length is a `u8` for a bound up to 255 and a `u16` above it. |
| Raw bytes | The remaining bytes of the message, within the field's bounds. A raw tail is the last field. |

The crate implements field encodings as protocols need them. A definition
states each field's range, maximum size, and number of handles. The
compiler checks that a definition fits the transport. A decoder refuses
truncation, invalid fields, and leftover bytes. Each value has one
encoding. An oversized value fails to encode before any bytes are sent.
Decoding never panics and never allocates.

A RESOLVE for `example.com` with id 1 and a deadline of 200 ticks uses
`01 00 05 c8 00 65 78 61 6d 70 6c 65 2e 63 6f 6d`. The largest
deadline is 1,000 ticks. With a full 250-byte name, the request fits
in 255 bytes. A successful RESOLVE reply is 13 bytes. Only
`BadResponse` carries a problem code, and that code must identify
the problem.

A handle travels in the kernel's handle array. Definitions specify order,
kind, and rights. Services refuse a wrong number of handles or any handle
they can identify as unusable before work. The receiver closes each
handle it does not keep. Both boot services check received kinds and
rights before performing work. They use `handle_info` to read channel
limits. Clients move the service reader in HELLO, then use `channel_call`
for requests with replies. The service copies the kernel's ID into the
reply. [ADR 0046](0046-handles-and-messages.md) defines the channel operations.

### Counting shared memory

Counting protocol 2.1 adds `COUNT_MEMORY`, operation 3. The
request body is the little-endian `u64` length of the prefix to read,
from one byte through 1 MiB. The request carries one anonymous memory
object with `READ`. The service rejects a length outside the object or a
handle it cannot read. It maps the prefix, rounded up to whole pages,
with read-only current and maximum permissions. The reply uses the same
three count fields and correlates with operation 3. A client that needs
this operation proposes 2.1. The service answers `Unsupported` for
operation 3 on a connection that proposed 2.0. File-only clients still
propose 2.0 and send operation 1.

The client keeps the bytes stable until the reply. The service can count
bytes that change if the client breaks that rule. The mapping uses no
kernel message payload for the counted bytes. The service unmaps before
replying and closes its copy of the handle. A client can end its own wait
or close its endpoint, and the service may finish counting up to the cap.
It disconnects when the result cannot be sent to a closed peer or full
reply queue. The service applies no separate processing timeout.

### Streams

Stream messages have no correlation id and carry no handles. Kind 1 is
data with 1 to 255 bytes. Kind 2 is client shutdown with no body, sent
once after its last data. Kind 3 is service close with one status byte,
sent once after the service's last data. Senders retain data when the
queue is full, and when a send returns `OutOfMemory` because no memory is
left for messages. That says nothing about the receiver, so they try
again. A channel that ends before close leaves the reason
unknown. A malformed message or one in the wrong direction ends the
stream. The service attempts to send close with `BadRequest` before
aborting it. A client closes its channel when it receives such a message.
Closing the client's channel aborts the TCP connection even after
shutdown.

A stream belongs to the client whose `OPEN` made it, and a client keeps its
control channel as long as its streams. When the control channel ends, the
service aborts the client's streams and frees their places before another
client can take the place of that one. This is so for a client that closes the
channel, one that ends, and one the service disconnects because it broke
the protocol or did not read its replies. A connection whose stream has
already ended is finished by TCP alone. The service refuses an `OPEN` with
`BadRequest` if the stream has room for less than 256 bytes, if it can carry
handles, or if its other end has no reader. A client creates it with
`channel_create(256, 0)`. The kernel's `call` is unavailable on streams because
stream messages carry no request id.

The service notices the end of a control channel when it next reads it. While an
`OPEN` or another request is in progress, that is when the request is answered,
within its timeout.

### Outcomes and refusal

| Value | Meaning |
| --- | --- |
| 0 | The operation completed. |
| 1 to 127 | Failure without an effect the client needs to check. No such effect can occur later. |
| 128 to 255 | Failure with a possible or known effect the client needs to check. |

Shared codes are 0 `Ok`, 1 `TimedOut`, 4 `Busy`, 6 `BadRequest`,
7 `Unsupported`, 127 `AuditUnavailable`, and 128 `OutcomeUnknown`. A service
returns 127 when an operation must be audited and there is no room for its
record, see [ADR 0053](0053-event-log-and-audit.md). A service uses `TimedOut`
only when it can keep the operation from taking effect. A status on
stream close describes why the connection ended and is not an operation
outcome. Clients interpret unknown outcome codes by range. A client that
loses a reply or reaches its own deadline treats the result as unknown.
It repeats a request only when its definition permits a retry.

A service drops messages and closes unused handles on the shared
connect endpoint when the message is not a usable HELLO. It never sends
a reply on or closes the shared endpoint because of such a message. On a client's
channel, it takes no further request if the header is too short, the id is
zero, or the operation is in the reply direction. It closes the channel
when it has finished with the older requests. It answers an unknown
operation with `Unsupported` and a known operation with invalid fields
or handles with `BadRequest`. HELLO on an established channel gets
`BadRequest`. A client closes its channel on a malformed reply and treats
the outcome as unknown. If a
request send finds a closed peer, the client drains the reply queue
first. When that send queued nothing and there is no reply, the service
is gone.

### Evolution

A published message is fixed within its major version. A new field,
closed enum value, or flag requires a new operation or event and a new
minor version. A new operation or event also raises the minor version.
A new outcome code can use a minor version because
clients understand the ranges. Changing or removing an operation
requires a new major. Numbers are never reused. Network operation 1
and counting operation 2 are retired. A service speaks one major
version. Each boot image builds both peers together. A protocol must state how long it serves
an older major before its peers can be installed independently.

## Conventions for later protocols

- Use one crate per protocol under `protocols/`, licensed MIT OR Apache-2.0.
- One side asks and the other answers. A protocol that needs requests in
  both directions uses two channels.
- Define each message's fields, ranges, handles, possible outcomes, and
  effects. State whether repeating the request is safe. A failed reply
  has only its header and carries no handles unless its definition
  specifies a failure payload or handles.
- State how many requests a client may have waiting. The default is one.
  More than four requires the service to retain replies it cannot queue.
- State whether replies can arrive out of order and whether and how a
  request can be cancelled. By default, replies arrive in order.
  Closing a channel cancels what can still be cancelled and leaves the
  rest unknown. So does giving up the reader. A client that keeps a
  writer can then wait until the service closes its end. A service does
  that only after it has finished with everything that came through the
  channel, see [ADR 0052](0052-service-lifecycle.md#what-a-service-does).
- State the largest deadline for each operation. Deadlines are relative
  ticks.
- Allocate known partial-result codes starting at 129. Include progress
  fields where the client needs them.
- Give a resource with its own lifetime its own channel by default. The
  client makes it and sends one end.
  Queue or object limits may justify sharing a channel. Use memory
  objects for bulk transfer.
- Check the largest message size at compile time.
- Keep vectors in a text file beside the crate, one `name|hex` line per
  message. A test requires one for every operation, event, and status.

## Why this format

The network protocol had handwritten codecs and the counting protocol
repeated its layouts in both programs. The network service already
allowed 250-byte DNS names and 255 bytes of stream data. A two-byte id
and a two-byte lookup deadline keep the full name in 255 bytes. A
one-byte stream tag keeps the full data payload in 256 bytes.

A header with a four-byte id would cut the name to 248 bytes under the
same limit. A per-message version would cut the stream payload to 254.
Omitting a HELLO response saves one exchange but loses the distinction
between acceptance, refusal, and service death. ABI 1.6 and later use the same
two-byte ID field for kernel reply matching.
[Kernel ABI transition](0033-kernel-abi-transition.md)

A trial compared declarative macros with `zerocopy`, `postcard`, and
`minicbor`. Only `zerocopy` and the macros kept both payload limits and
one encoding per value. `zerocopy` still needed separate validation for
variable fields and, with ordinary Rust primitives at the API boundary,
duplicated field layouts. Its derive also needed a second major of
`syn`. The other encodings did not preserve both limits. The trial
built `fetch` in 116 pages with the macros or `zerocopy` and 117 with
`postcard`. That trial kept the old header in the application builds.
Declarative macros cover both fixed and variable messages with one
definition and no external dependency.

## Consequences and verification

Both services allow one outstanding request per client and try to
reply in request order. They drop a client whose reply queue is full.
Closing a channel cancels work the service can still cancel. An ordinary
reply that the kernel has no memory for counts as one the client did not
take, so the service disconnects the client. A reply to `channel_call` needs
no new memory. Deadlines are relative ticks. The counting operation reads at
most as many bytes as the file has when it starts. It changes the offset of
the shared open file and may return an unknown outcome after consuming data.
TCP has its own channel to carry its lifetime and backpressure. Bulk
data beyond the channel envelope belongs in a memory object.

Host tests verify number inventories, golden encodings, strict lengths,
canonical fields, and single-bit changes. QEMU cases exercise the service
loops, refusals, and isolation between clients. The `netd` and `services`
guests check that a reply sent in the request direction closes only that client.
The `tcp` guest checks that the service rejects a read-only stream grant
before opening a connection and that a closed stream leaves its sibling
visible in the connection list. It also checks that streams end with the
client that opened them, and that a transfer survives a time without memory
for messages.

The first v2 release image used 117 pages for `fetch`, compared with 116
at the starting revision. It keeps three of the 120 permitted pages
free. See [status](../status.md#m28-service-wire-format) for final page
counts and check results. See [invariants](../invariants.md) and the
[prototype channel decision](../archive/adr/0021-multi-source-waits-endpoint-transfer-services.md)
for the transport contract.
