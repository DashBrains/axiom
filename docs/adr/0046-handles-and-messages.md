# ADR 0046: Handles and messages

- Status: accepted
- Date: 2026-12-28

## Decision and scope

Sending a handle takes it away from the sender. A copy is an explicit
request. Only one handle in the system can receive from a channel end, so a
program cannot keep reading a channel end it gave away. Every
received handle arrives with its kind and rights. Every message names the
process that sent it. A new operation, `channel_call`, sends a request and
waits for its reply.

**Changed by [ADR 0061](0061-atomic-waits-wait-sets-timers-and-clocks.md#conditions).** `object_wait`
has replaced `channel_wait` and `WaitEntry` in ABI version 1.11. It waits for conditions of one object
and returns those that hold. What this record says about the two is history, except the times at which
an end is ready to receive, ready to send, or without a reader. Those are now readable, writable, and
closed. A wait for room that a message on a second endpoint cancels needs a wait set, which ABI version
1.12 has.

| Part | Built by |
| --- | --- |
| `channel_wait`, memory objects in messages, and `TRANSFER` on every old path, on the old channels | Shared memory and IPC readiness, Mechanisms stage |
| New channels, move, limits, handle information, sender label, `channel_call` | Messages, Mechanisms stage |
| Fault-port writer grants and the unique receiver | Built in ABI 1.22, see [ADR 0050](0050-exceptions-and-foreign-execution.md#fault-ports) |
| Removal of `channel`, `send`, and `receive` | Kernel interface break, Service boundary stage |

[ADR 0043](0043-service-message-format.md) defines service messages. This
record uses its words for version, request id, sender, and outcome, and
changes none of its bytes. [ADR 0044](0044-kernel-abi-version-and-entry-library.md)
defines `Handle`, "no effect", records, versions, and error ranges.
[ADR 0045](0045-memory-objects-and-user-copy.md) defines how a call reads and
writes the buffers below, and in which order it checks for errors. It adds its
results for absent pages to every call that takes a pointer.

## Terms

| Term | Meaning |
| --- | --- |
| Endpoint | One end of a channel. Messages sent on one end go to the queue of the other. |
| Reader | The one handle to an endpoint that has `READ` |
| Writer | Any handle to an endpoint that has `WRITE`. The reader can also be a writer. |
| Move | The receiver gets the handle and the sender loses it |
| Outstanding call | A `channel_call` whose request is queued and whose reply has not arrived |
| Abandoned call | A call that ended before its reply arrived |

## Handles

### Moving and copying

| Right | Allows |
| --- | --- |
| `TRANSFER`, new, bit 5 | The handle can leave the process |
| `DUPLICATE` | The holder can make another handle with the same or fewer rights |

Every path into another process needs `TRANSFER`: a message, the old `send`,
and a `spawn` grant. A copy on any of them also needs `DUPLICATE`. The old `send`
and `spawn` always copy. They check both rights from the first release in which a
memory object can travel, which comes before the new channels. The receiver's
rights are a subset of the source's, and the sender can leave out `TRANSFER` to
stop the receiver from passing the handle on.

A transferred handle keeps every revocation guard of its source. It also gets those of
the endpoint handle it is sent through and those of the reader that receives it, unless
it is lent. In a reply, the reader's guards are those at the arrival. See [ADR
0049](0049-revocation-domains.md). A handle that is revoked while it is queued, or that
would need a fifth guard, still arrives with rights 0, and each use of it returns
`Revoked`. With a fifth guard the kernel lets go of the object in the same hold, so an
endpoint loses its reader at once. The message is not lost. A moved memory object handle
does not remove the sender's mapping, so a receiver must not assume that the content is
stable.

A kind can travel when its queued references have a bounded release path.
Channel endpoints, memory objects, and the console can travel. So can files,
directories, and the network device until the break. Native messages can
carry a process whose first thread started and an address space with `TRANSFER`.
[ADR 0063](0063-delegated-process-control.md#how-handles-travel) describes
how teardown breaks cycles that include process handles.

### One reader for each endpoint

An endpoint made by `channel_create` has at most one handle with `READ`, in
any table, queue, or reply. A duplicate, a copy in a message, or a `spawn` grant
that asks for `READ` on such an endpoint fails with `AccessDenied`. The reader can
only move. Handles with `WRITE` alone can be copied, so many clients can
still share the connect endpoint of a service.

The endpoint loses its reader for good when that handle is closed, moved without
`READ`, or revoked, or when its process ends. The queued messages are then dropped
and their handles closed.

This closes the known fault in which a program keeps a copy of the end it
gave to a service, reads a message first, and leaves the service waiting. The
service holds the only reader, so nobody outside it can take the message. The
kernel enforces this when a handle is made, and no service has to check for it.

A sender may keep a copy of that end with `WRITE` alone. Sending on it only fills
the queue of the end the sender kept, so only its own connection is affected.

### Finding out what a handle is

`channel_receive` and `channel_call` report the kind and rights of each
received handle. A service compares them with its message definition before it
starts work, and answers `BadRequest` if they do not fit.

`handle_info` gives the same facts for any handle the caller holds, such as
one from its start grants, and needs no right. For a channel it also gives the
limits. A service uses it when a client connects. If the client's channel cannot
carry the service's largest reply, the service refuses the HELLO. If not even the
refusal fits, it closes the channel.

The kernel does not check a message against a definition. It would have to know
every protocol.

### Both ends of one channel in one service

The kernel does not prevent this. A process normally holds both ends when it
creates a channel, and the kernel cannot tell that case from a client that
connects both ends to one service. The services handle it.

If both ends come in a HELLO, the message format shows it. Each service sends
its answer into the other end. There it is a reply where the service expects a
request, and the service closes that client.

A stream carries no such answer, and two ends in two `OPEN` requests can stay
silent for good. The rule on owners in [ADR 0043](0043-service-message-format.md#streams)
covers that. A stream ends with the control channel of the client that opened
it. So it does not matter who holds the other end, also when that is a client
of another service. Such a chain ends from the client that is gone.

Two cases would have no first end. Two clients of the network service could make
each other's control end a stream. A client could also move its own control end
into the queue of a stream that the service does not read, because the TCP
connection takes no more data. The service therefore accepts only a stream on a
channel for zero handles. No endpoint can enter its queue, and a control channel
that has sent an `OPEN` is never such a channel.

## Messages

### Limits

| Limit | Value |
| --- | --- |
| Largest `max_bytes` of a channel | 8,192 |
| Largest `max_handles` of a channel | 8 |
| Messages queued at an endpoint | 4 |
| Calls outstanding or abandoned at an endpoint | 16 |

The creator chooses `max_bytes` and `max_handles` for each channel, and they
apply in both directions. A protocol states the envelope it uses, and both
current protocols keep 256 bytes and four handles. Whoever creates the connect
channel of a service gives it the size of HELLO and one handle, so no client can
queue a message there that the service cannot take.

The first two limits can rise later as an addition, because a channel keeps
the limits it was made with. Larger data travels in a memory object. The kernel
allocates memory for a message before the send takes effect. The kernel
reserves the allocator's rounded payload size before allocating. Payloads
on new channels share a 1 MiB limit, one quarter of the kernel heap.
A send above that limit returns `OutOfMemory` and has no effect.
An empty message uses none of the limit. Receiving a message or
discarding its queue returns its charge.

One program can use up this allowance for all programs. The charge caps
the heap memory that queued payloads can hold. Job quotas will replace
the shared limit. Until then a new request can fail with `OutOfMemory`. If
a boot service cannot send the answer to a HELLO or an ordinary reply for that
reason, it closes that client's channel, which also ends its streams. Data
on an open stream waits instead.

### Calls

| Call | Arguments | Right | Result |
| --- | --- | --- | --- |
| `channel_create` | `max_bytes` `u32`, `max_handles` `u32`, pointer to `ChannelPair` | None | 0 |
| `channel_send` | endpoint, bytes, length `u32`, `HandleTransfer` array, count `u32` | `WRITE` | 0 |
| `channel_receive` | endpoint, bytes, capacity `u32`, `ReceivedHandle` array, capacity `u32`, pointer to `MessageInfo` | `READ` | 0 |
| `channel_call` | endpoint, pointer to `CallRequest`, deadline `u64` | `READ` and `WRITE` | 0 |
| `channel_wait` | `WaitEntry` array, count `u32`, deadline `u64` | See [readiness](#readiness-and-closure) | Index of the first ready entry |
| `handle_info` | handle, pointer to `HandleInfo` | None | 0 |

New endpoints have `READ`, `WRITE`, `DUPLICATE`, and `TRANSFER`. Here
`DUPLICATE` allows copies with `WRITE` only. `channel_send` and
`channel_receive` never wait for a message or for queue space.

A capacity above the channel's limit counts as the limit. A pointer whose length,
count, or capacity is 0 is neither read nor written.

| Record | Size | Fields in order |
| --- | --- | --- |
| `ChannelPair` | 16 | first `Handle`, second `Handle` |
| `HandleTransfer` | 16 | handle `Handle`, operation `u32` (0 move, 1 copy, 2 move lent memory, 3 copy lent memory), rights `u32`. The receiver gets exactly these rights, or 0 if the handle arrives dead. The kernel refuses what cannot be lent from the start. Until revocation domains exist, 2 does what 0 does, and 3 what 1 does. |
| `ReceivedHandle` | 16 | handle `Handle`, kind `u32`, rights `u32` |
| `MessageInfo` | 32 | byte count `u32`, handle count `u32`, sender label `u64`, two reserved `u64` |
| `WaitEntry` | 16 | endpoint `Handle`, condition `u32` (1 ready to receive, 2 ready to send, 3 the other end has no reader left), reserved `u32` |
| `HandleInfo` | 32 | kind `u32`, rights `u32`, label `u64`, `max_bytes` `u32`, `max_handles` `u32`, flags `u32` (1 the handle has a guard, 2 the other end of a new channel has no reader left), reserved `u32` |

In `HandleInfo`, the label is that of the process, thread, job, or domain for a handle to
one, and the two limits are those of a channel. Both are 0 for every other kind. Flag 2
is set when a send to the other end would return `PeerClosed`, because it has no reader.
Messages can still wait in this end's own queue. For an endpoint made by the old
`channel` the flag is always clear.

### Failures

A failed send or receive has no effect. The sender keeps its handles, and a
queued message stays queued. The output record of a failed call is not written.
If several rows of a table apply, the call returns the first. The rows follow the
[stages of a call](0045-memory-objects-and-user-copy.md#the-stages-of-a-call).

| Failure of `channel_send` | Result |
| --- | --- |
| Stale or dead handle, wrong kind, no `WRITE` | `InvalidHandle`, `Revoked`, `WrongKind`, `AccessDenied` |
| An endpoint made by the old `channel` | `Unsupported` |
| More bytes or handles than the channel allows, an unknown operation or right, or a bad buffer | `InvalidArgument` |
| One handle value listed twice | `InvalidArgument` |
| A listed handle is stale or dead | `InvalidHandle`, `Revoked` |
| A listed handle names the sending endpoint or the destination, through any handle value | `InvalidArgument` |
| A listed handle lacks `TRANSFER`, `DUPLICATE` for a copy, or a requested right, asks to copy a reader or a fault port with `READ`, or asks to move the receiver of a fault port, whatever rights it names | `AccessDenied` |
| A listed handle has a kind that cannot travel, is a process that never started, is an endpoint made by the old `channel`, would need a fifth guard, or is lent and is not normal memory or names `EXECUTE` | `Unsupported` |
| The other end has no reader | `PeerClosed` |
| Ordinary message only: the queue is full | `Busy` |
| Ordinary message, or a reply that fits: a listed endpoint cannot be queued now, see below | `TransferBlocked`, error code 24 |
| Ordinary message only: no room in the job of the channel, in the shared payload allowance, or in memory | `QuotaExceeded`, `OutOfMemory` |

After the row on the reader, and in the same hold of the lock, the kernel decides
what the message is. [Matching a reply](#matching-a-reply) explains the terms.
On an endpoint that has used `channel_call`, this needs the first two bytes. If their page is
absent, the send waits for it before it looks at the queue.

| The message is | What a successful send does |
| --- | --- |
| Ordinary: it carries no id of a kernel call, or the destination never used `channel_call` | Enters the queue |
| A reply that fits an outstanding call | Goes into the memory of the call. It needs no queue place, so a full queue cannot block it. If the send fails, the entry of the call stays. |
| A reply that is larger than the call allows, in bytes or handles | Is dropped. The call ends with `OutcomeUnknown`. |
| Any other reply: late, second, or unknown | Is dropped |

A send whose message is dropped returns 0, because the service cannot act on
the difference. Its moves and copies count as done. The kernel closes the handles
the receiver would have got, one after another, after it has released the lock.

| Failure of `channel_receive` | Result |
| --- | --- |
| Stale or dead handle, wrong kind, no `READ` | `InvalidHandle`, `Revoked`, `WrongKind`, `AccessDenied` |
| An endpoint made by the old `channel` | `Unsupported` |
| A bad buffer | `InvalidArgument` |
| The queue is empty | `PeerClosed` if the other end has no writer, otherwise `Busy` |
| The message does not fit the caller's buffers | `BufferTooSmall`, error code 23 |
| The caller's table has no room for the handles, in its job or at all | `QuotaExceeded`, `OutOfMemory` |

| Failure of the other calls | Result |
| --- | --- |
| `channel_create` with `max_bytes` of 0, a value above a limit, or a bad pointer | `InvalidArgument` |
| `channel_create` without room for the channel or its two handles, in the job or at all | `QuotaExceeded`, `OutOfMemory` |
| `handle_info` with a stale or a dead handle, or a bad pointer | `InvalidHandle`, `Revoked`, `InvalidArgument` |
| `channel_wait` with a count of 0 or above 8, a bad pointer, an unknown condition, or a nonzero reserved field | `InvalidArgument` |
| `channel_wait` with a stale or dead handle, one that is no channel, or one without `READ` to receive or `WRITE` for the other conditions | `InvalidHandle`, `Revoked`, `WrongKind`, `AccessDenied` |
| `channel_wait` with condition 3 for an endpoint made by the old `channel` | `Unsupported` |
| `channel_wait` when no entry is ready at the deadline | `TimedOut` |

The rule against cycles stays. An endpoint enters a queue only if it is not
the destination, its own queue holds no endpoints, and the destination is in
no queue. `TransferBlocked` means one of the last two. No wait reports when it
ends. It ends when the messages that carry endpoints are received.

A program that offers the channel's limits never gets `BufferTooSmall`. A service
keeps one free handle slot so that it can always receive from its connect
endpoint.

### Readiness and closure

An end can lose its reader and its writers separately. Handles in queues and in replies
count. A revoked reader stops counting at once. A revoked last writer, and a revoked
endpoint in a queue, stop counting when the kernel has withdrawn them, shortly after.
Until then a receive returns `Busy`, a transfer can return `TransferBlocked`, and a new
`channel_call` moves its handles and ends with `OutcomeUnknown`, see [ADR
0049](0049-revocation-domains.md). Neither can come back, because rights never grow.

| State of the other end | A send to it | A receive when the queue is empty | A new `channel_call` |
| --- | --- | --- | --- |
| A reader and a writer | Works | `Busy` | Works |
| No reader, but a writer | `PeerClosed` | `Busy`, because a message can still come | `PeerClosed` |
| A reader, but no writer | Works | `PeerClosed` | `PeerClosed`, because nobody can reply |
| Neither | `PeerClosed` | `PeerClosed` | `PeerClosed` |

An old channel has no such states. As today, its end is closed when its last handle
goes. A revoked handle goes when it is withdrawn. Until then a `send` to that end
follows its usual rules, and what it queues is dropped with the end. A handle that
arrives gets the guards of the handle that received it.

| Wait | Ends when |
| --- | --- |
| Ready to receive, in `channel_wait` and `wait_any` | A message is queued, or the other end has no writer left |
| Ready to send, in `channel_wait` | The other queue has room, or the other end has no reader left |
| The other end has no reader left, in `channel_wait` | That |
| A `channel_call` that waits for its reply | See [results](#results) |
| Any other wait | A handle it uses is closed, moved, or revoked. It returns the error of that handle. |

`channel_wait` works on old and new channels. It comes with the shared memory work,
because a sender of bulk data has to wait for room, and `wait_any` has no place for
a condition. The deadline has the same form as that of `channel_call`.
With 0 the call only looks, and all ones never passes. A program that wants to cancel
a wait from outside lists a second endpoint, and a message there ends the wait.

Each event in the tables wakes the waits it can end. Readiness is a hint. Another
thread can take the message or the room first, so the next call can still return
`Busy`, and the program waits again. A service whose client lost its reader sees
that at the next send.

### Provisional ABI 1.4

`channel_wait` uses provisional call number 73, after `address_space_protect`.
In a `WaitEntry`, the 32-bit handle from the
caller's table is widened to fill the 64-bit endpoint field. The other two
fields are little-endian `u32` values. The 1.0 dispatcher refuses the call.

For old channels, the receive condition watches this end's queue and the
send condition watches the peer's queue. The loss of the last reference
to the peer makes either condition ready. Condition 3 is reserved for the
new channels and returns `Unsupported` on an old endpoint. The kernel
copies the entries once, checks every handle on each pass, and registers
before checking readiness in the same hold of the object lock. A ready
entry wins over an expired deadline in that pass. A wait for an input page
uses the same deadline.

Old `send` and `spawn` continue to copy grants. A memory object owns
frames and holds no references to other objects, so it can travel on the
same paths as a file. Each message owns its copy until receipt or queue
destruction. The receiver can map the object, but its handle must contain
the rights for the requested maximum, including permissions the mapping
does not initially use.

### Provisional ABI 1.6

ABI 1.5 added calls 74 through 77 for `channel_create`, `channel_send`,
`channel_receive`, and `handle_info`, in that order. ABI 1.6 adds
`channel_call` as call 78.
As in `WaitEntry`, a handle occupies eight bytes in each of the new records,
with the 32-bit table value in the low half. The receive call passes the
`MessageInfo` address in `r9`. `handle_info` reports the original 256-byte
and four-handle limits for an old channel. A 1.0 dispatcher still refuses
provisional calls.

The current implementation counts native channel rights in tables and queues.
The reaper withdraws the rights after the last thread stops. It releases an
unread queue in the reader's teardown step. When that queue held the last
handle to a process, the reaper links that process to the one being torn down.
A queue discarded by an ordinary close or a dropped reply makes no such link.

ABI 1.21 lets native sends, requests, and replies carry a process that has
started and an address space that has `TRANSFER`. A creator can also use
[`process_install`](0063-delegated-process-control.md#the-calls) to move or copy
a batch into a stopped native process. It uses the same source checks, forbids lent
transfers, refuses a foreign target with `Unsupported`, and can move the reader with its queue intact.

The rows for revoked handles, a fifth guard, fault-port receivers, and job
quotas apply when their mechanisms exist. Until then, the guard flag is clear
and lent memory is checked as specified above. The boot services and their
clients use the message calls.

## Sender label

Each process, thread, job, and domain gets a label when it is created, from one count. It
is a nonzero `u64` that is never used again until the system restarts. After the last one,
creating any of them fails with `OutOfMemory`. Label 0 means the kernel. A
process cannot choose or change its label.

The kernel stores the label of the sending process with the message. It
stays correct after the sender ends and after the channel end moves to
another process. It names the direct sender only. A service that forwards a
request sends under its own label, and what it says about the first requester
is a claim. A label is not a handle and grants nothing. A service may compare
labels and record them. A creator that holds a process handle reads the label
with `handle_info`.

## `channel_call`

`CallRequest`, 64 bytes:

| Offset | Field | Size |
| --- | --- | --- |
| 0 | Request bytes, pointer | `u64` |
| 8 | `HandleTransfer` array, pointer | `u64` |
| 16 | Reply bytes, pointer | `u64` |
| 24 | `ReceivedHandle` array, pointer | `u64` |
| 32 | `MessageInfo`, pointer | `u64` |
| 40 | Request length | `u32` |
| 44 | Request handle count | `u32` |
| 48 | Reply capacity in bytes | `u32` |
| 52 | Reply capacity in handles | `u32` |
| 56 | Flags, 0 | `u32` |
| 60 | Reserved, 0 | `u32` |

The deadline is a time of the monotonic clock in nanoseconds, or all ones for
none ([ADR 0061](0061-atomic-waits-wait-sets-timers-and-clocks.md#calls-and-units)). It
covers the whole call. The kernel rounds it up to a tick once, at entry, so it never
passes earlier than asked. If it has passed already, 0 included, the call returns
`TimedOut` without an effect, unless another failure comes first. The deadline is an
argument and not a field, because reading the record can itself wait for a page.

### Matching a reply

The first two bytes of a request are its id under ADR 0043. In the queued
copy, the kernel replaces them with an id from 0x8000 to 0xFFFF, the range ADR
0043 reserves for this. The service copies the id into its reply, as it does for
every request. When a message is sent with `channel_send`, the kernel compares its
first two bytes with the calls of the destination. On a match it hands the reply
to the waiting thread and puts the caller's own two bytes back. A request from
`channel_call` is never compared and always goes to the queue, so two calls that
cross do not answer each other.

A reply arrives in one hold of the lock. In it the kernel compares the clock with
the deadline of the call. A reply that arrives at or after the deadline is late,
even if the caller has not run since.

The kernel takes ids in rising order and starts again at 0x8000 after 0xFFFF,
skipping the ids of outstanding and abandoned calls. It compares only on an
endpoint that has used `channel_call`. A client may use both ways on one
channel. It picks ids from 1 to 0x7FFF for requests it sends itself, and those
replies arrive in its queue. Streams carry no request id, so they cannot use
`channel_call`. HELLO does not use it either, because the answer comes on another
channel.

The kernel matches the id and nothing else. The protocol code of the client checks
the direction and the operation of the reply. If either is wrong, it treats the
outcome as unknown and closes the channel, as for any malformed reply.

### Who owns the right to reply

The right to reply is the entry for the id at the caller's endpoint. It
allows one reply. Any writer of the other end can use it. If the reader of that
end moves to another process, its queue and the entries stay, and the new holder
may answer.

| Event | Entry | Handles in the reply |
| --- | --- | --- |
| The first matching reply arrives | Removed | Go to the caller |
| The first matching reply arrives, but is larger than the call allows | Removed | Closed by the kernel |
| The call ends without a reply | Kept as abandoned. Its id is not reused. | None |
| The late reply to an abandoned call arrives | Removed. The id is free again. | Closed by the kernel |
| A reply arrives after the deadline, before the caller has noticed it | Removed. The call ends with `OutcomeUnknown`. | Closed by the kernel |
| A second reply, or one with an id in the kernel range that no entry has | None | Closed by the kernel |

A late, second, or unknown reply never reaches the queue. Abandoned entries stay
with the endpoint when it moves.

This protects a client from late replies. It does not protect it from a service
that breaks the protocol. A service that answers one request twice can match a
new call after the ids start again, more than 32,000 calls later. Such a service
can also give that client a wrong answer at any time.

### From request to delivery

1. **Request.** The kernel checks every argument. The reply buffers must be mapped
   for writing, but their pages may be absent. It allocates memory for the largest
   reply the caller allows and reserves its handle slots before any moved
   handles leave the table. That reply memory counts against the shared
   payload allowance, like a queued payload. In the same hold of the
   lock it queues the request and enters the call at the endpoint. The next hold
   looks for the reply and registers the wait, so a reply in between is not lost.
   From here on, handles in the request belong to the service.
2. **Arrival.** The kernel moves a reply that fits, and its handles, into the memory
   of the call, under the lock. This moment decides between the reply and everything
   else that could end the call. The entry is gone, so the call no longer counts
   among the 16.
3. **Delivery.** The caller copies the reply out by the loop of ADR 0045. Handles
   enter the table in the same hold of the lock as the copy. The loop uses only the
   reply, the reserved slots, and the saved addresses of the reply buffers. It waits
   only for pages it writes. It looks up no endpoint, so closing, moving, or
   revoking the caller's handle after the arrival changes nothing.

The deadline does not cancel a reply that has arrived. If its buffers are
present, the caller copies it even when it runs after the deadline. The deadline
only ends a wait for an absent page during delivery.

The thread object owns the memory, the reserved slots, and the reply with its
handles. No other call can use the reserved slots. When the call completes, with
success or not, the kernel releases the memory and every slot it did not fill. If the
reply was not delivered, it is dropped and its handles are closed. A thread that has to
stop does the same itself before it stops. All of this happens once.

An endpoint in a reply that waits for delivery counts as queued at the caller's
endpoint, both for the rule against cycles and for the release limit. The count
belongs to the endpoint object, which the call keeps alive. It ends when the reply
is delivered or dropped, wherever the caller's handle is then.

### Results

Once the request is queued, every failure is `OutcomeUnknown`.

| What happens | Result | Effect |
| --- | --- | --- |
| The reply is delivered | 0. Reply bytes, handles, and sender label are written. | The reply says |
| A handle without `READ` or `WRITE` | `AccessDenied` | None |
| A request shorter than two bytes, a bad reply buffer, overlapping outputs, or a nonzero flag or reserved field | `InvalidArgument` | None |
| The other end has no reader or no writer | `PeerClosed` | None |
| Any other failure from the `channel_send` table | That error | None |
| 16 calls outstanding or abandoned | `TooManyCalls`, error code 25 | None |
| No room in a job, no memory, or no slots for the reply handles | `QuotaExceeded`, `OutOfMemory` | None |
| The deadline has passed before the request is queued | `TimedOut` | None |
| Before the reply arrives: the deadline passes, the other end loses its reader or its last writer, or the caller's handle is closed, moved, or revoked. A `handle_replace` that keeps `READ` does not end the call. | `OutcomeUnknown`, error code 128 | Unknown |
| The reply is larger than the caller allowed, a reply buffer is no longer writable or cannot be supplied, or the deadline passes while delivery waits for a page | `OutcomeUnknown`. The reply is dropped and its handles closed. | Unknown |
| The calling thread ends | The call never returns | Unknown |

The errors follow the order of the `channel_send` table. A request is always an
ordinary message there. The checks of `CallRequest` come where that table checks
its records, `PeerClosed` keeps its place, and `TooManyCalls` comes just before
`OutOfMemory`. A client that gets `TooManyCalls` waits for its other calls or
reconnects. One that gets `PeerClosed` can still read its queue, which may hold an
earlier message.

`OutcomeUnknown` covers a request that the service never read, because the
caller cannot rely on that. The kernel never sends a request again. The
caller repeats it only when the protocol says that this is safe. A service
outcome inside a reply is separate from the result of the call.

## Old and new operations until the break

| | Channel from `channel` | Channel from `channel_create` |
| --- | --- | --- |
| Old `send`, `receive` | As today, and `send` checks `TRANSFER` | `Unsupported` |
| New operations | `Unsupported` | As above |
| `wait_any`, `channel_wait`, `close`, `duplicate`, `handle_info` | Work | Work |

The two sets stay apart so that an endpoint with several readers can never arrive in a
new message, and an old program never meets a message it cannot receive. An old `send`
or a `spawn` grant can still carry a new endpoint with `WRITE` alone. It cannot carry a
reader. A parent that starts its own service can move the new channel reader
with [`process_install`](0063-delegated-process-control.md#the-calls).

`TRANSFER` starts to count in the release that lets memory objects travel. From
then on, the kernel names it itself in two places where no program chooses the
rights: the handles with `DUPLICATE` that it grants to the programs it starts
itself, and both endpoints of the old `channel`. Everywhere else the version in the
caller's note decides what `duplicate`, `open`, the old `send`, and `spawn` grant:

| Caller | Rights of the new handle |
| --- | --- |
| 1.0 | It can name the rights of version 1. Naming `EXECUTE` or `TRANSFER` returns `InvalidArgument`, as today. When it names `DUPLICATE`, the new handle also gets `TRANSFER` if the source has it. For `open`, the source is the directory. |
| Any other | Exactly the rights it names. `open` accepts `TRANSFER` from it, and needs that right on the directory, as for every other right. |

A 1.0 program can therefore pass on what it could pass on before. Nothing adds
`TRANSFER` to a handle whose source lacks it, so a creator that left it out keeps
the handle in the process, also if a 1.0 program holds it.

Old calls keep their meaning and their order of writes. A client of a service that
has moved to new channels must be rebuilt.

The network and counting boot services use new channels. The kernel
creates a connect channel with room for one HELLO and one handle per
message. It moves the only reader into the service and keeps a writer
that can be passed on. Clients move the service end of their own
256-byte, four-handle channel in HELLO. They use `channel_call` for
correlated requests. Streams use `channel_send` and `channel_receive`.
`wc` reports that there is no counting service when it has no connect
grant, and a gone service when the grant has lost its peer.

## Alternatives

| Alternative | Why not |
| --- | --- |
| Copy by default, as today | Each send adds a holder. A sender that forgets to close its copy hides the end of a connection and widens what a revocation must reach. |
| Close the sender's handles when a send fails | Zircon's plain write does this. The caller would lose a handle to a full queue. |
| Let a service ask whether another reader exists | The answer can be old by the time it arrives, and each service must remember to ask. |
| A message definition in the kernel | The kernel would parse every protocol to check handles that it can simply describe. |
| A one-shot reply handle for each call | It makes a missing reply visible when the handle closes, and lets another process answer. It also costs a handle slot and an object for each request. The flags of `CallRequest` and the reserved fields of `MessageInfo` leave room to add it. |
| Use each call id only once for each channel | A busy client would have to reconnect after 32,768 calls. The only gain is against a service that breaks the protocol. |
| Reuse the id of an abandoned call | A late reply could complete the wrong call. |
| Take back an unread request at the deadline | The moved handles would need reserved places to return to. A later record can add it. |
| 65,536 bytes and 64 handles, as in Zircon | Four queued messages would take 256 KiB for each endpoint, before jobs can charge for it. |
| One limit for all channels | A client could queue a message on a connect endpoint that the service has no room for. |

Zircon's [call](https://fuchsia.dev/reference/syscalls/channel_call) also
puts an id from a reserved upper half into the message. Its document notes that
a late reply could match a new request after about 2^31 calls. This record
keeps abandoned ids out of use instead, because it has only 2^15 of them.
Zircon's [write](https://fuchsia.dev/reference/syscalls/channel_write_etc)
has the same choice between move and duplicate for each handle. seL4 uses
single-use reply capabilities, see the
[seL4 manual](https://sel4.systems/Info/Docs/seL4-manual-latest.pdf).

## Consequences

- `channel_wait` is a second call that waits on several handles. The record on wait
  sets decides whether it stays. `wait_any` is unchanged and still covers the
  network device.
- The constants `MAX_BYTES`, `MAX_HANDLES`, and `ENDPOINT_RIGHTS` and the calls
  `channel`, `send`, and `receive` go at the break. `QUEUE_MESSAGES` keeps its
  value.
- Services stop closing their own copy after a send. Code that sends a handle
  and still needs it must ask for a copy. Programs built for 1.n name `TRANSFER`
  where the receiver has to pass a handle on.
- Two processes cannot share the work of one endpoint by both reading it.
  Threads of one process can, through one handle.
- A program needs eight free slots to receive a message with eight handles.
  [ADR 0068](0068-growing-handle-tables.md) defines how the table grows and
  sets its temporary 1,024-slot cap.
- Releasing one endpoint can release 32 queued handles, and ending a thread can
  release 8 from a reply. Both release lists of the kernel have to grow with this,
  the one of 18 for a single object and the one of 72 for a chain. Losing a reader
  drops a queue while the endpoint lives on, and needs the same bound. A dropped
  reply releases up to 8 handles, and each can be the last one of an endpoint with a
  full queue.
- The kernel counts the usable writers of each endpoint and knows whether it has a
  reader. Close, move, revoke, and process end keep both correct. Losing the last
  writer wakes the calls that wait on the other end.
- A message of 8,192 bytes does not fit on the 16 KiB kernel stack beside other
  data. The kernel copies it straight into its allocated memory.

## Open decisions

None. [ADR 0063](0063-delegated-process-control.md) has settled how process and address
space handles travel.

## Invariants, tests, and evidence

[Invariants](../invariants.md) that change: H4 and R3 for `TRANSFER` and the one
reader, H7 because closing the reader drops the queue, O1 because a thread can own
a reply, X2 for the larger release lists, X3 for a reply that wakes its caller and
for the new closing events, X4 for memory allocated by a send, X6 for `channel_wait`
and the new channels, and X7 for the connect endpoint a service receives. X1 and X5
stay.

| Test | Shows |
| --- | --- |
| Move a handle | The sender's value is stale, the receiver's works, and reference counts do not change |
| Refused send, one per failure row, and pairs of rows | The first row wins, the sender keeps every handle, and the queue is unchanged |
| A stale endpoint beside a `CallRequest` or a transfer array on an absent page, and a count far above the limit | The error of the argument, without a wait and without a copy |
| Ask for a second reader by duplicate, copy, and `spawn` | `AccessDenied` each time |
| A client keeps what it can of an endpoint it handed over, and tries to receive first | The service gets its message, and another client is served, for both services |
| A client connects both ends of one channel | The service closes that client, and another client is served |
| A client gives both ends of one channel to the network service as streams, or one of them to the counting service in a HELLO, and ends | Both services have their places back, and another client can open a stream |
| Two clients of one program try to make each other's control end a stream | `BadRequest`, and all places are free once the program has ended |
| A client opens a stream on a channel that can carry a handle | `BadRequest`, and the channel is closed |
| Message memory is used up during a transfer on a stream | All bytes and the `CLOSE` arrive once there is memory again |
| A client connects a channel that is too small for a reply, by one byte and by more | The service refuses or closes it, and another client is served |
| A client connects a channel that just fits the largest reply | The service accepts it, and that reply arrives |
| Each closed state, reached by close, move, and process end, with a writer left over | The stated results, and every listed wait wakes |
| Two threads wait on one endpoint and one message arrives | One gets it and the other gets `Busy` |
| A message at each limit, and one over it | It arrives whole, or is refused |
| Received kinds, rights, and limits, for each kind that travels | They match the transfer and the channel |
| A handle without `TRANSFER` through old `send` and `spawn` from a 1.0 and a 1.n program, in the first release where memory objects travel, and later through a message | `AccessDenied` |
| `duplicate`, `open`, old `send`, and `spawn` with `DUPLICATE`, from a source with and without `TRANSFER`, by both kinds of program | `TRANSFER` is added only for 1.0, and only if the source has it |
| `EXECUTE` and `TRANSFER` named by a 1.0 program in each of these calls, and `open` with `TRANSFER` by a 1.n program | `InvalidArgument`, and a handle that can travel |
| A full queue, then a wait for room with `channel_wait`, on old and new channels. The other end drains, closes, or stays silent. A message on a second endpoint cancels. | The wait ends each time, or returns `TimedOut` at the deadline |
| Sender label from two processes, after the sender ends, and through a forwarding service | The direct sender each time |
| Each row of the call results | The stated code, handle counts, and queue |
| Both ends call at the same time | Each request reaches the other queue, and each call gets its own reply |
| A call when the caller's own queue is full | The reply is delivered, and the queue is unchanged |
| Late, second, unknown, and oversized replies with a moved endpoint inside, to a caller whose queue is full and to one whose endpoint is itself queued | The send returns 0, never `Busy` or `TransferBlocked`. The service has lost the handle, it is closed, and no entry is stuck. |
| A reply that fits, with an endpoint that cannot be queued | `TransferBlocked`. The service keeps its handles and can send the reply again. |
| A call to an end that never had, or has just lost, its last writer, by close, move without `WRITE`, revoke, and process end | `PeerClosed` with no effect before the request, `OutcomeUnknown` after it. With a writer still in a queue the call waits. |
| The last writer is revoked, and a call comes before and after the kernel has withdrawn it | Before, the call is queued, its handles move, and it ends with `OutcomeUnknown`. After, `PeerClosed`, and the caller keeps its handles. |
| An absent reply buffer, with a pager that refuses, one that never answers, and an unmap | `OutcomeUnknown`, never a code below 128 |
| A reply just before, at, and after the deadline, with the caller scheduled only afterward | Before it the reply is delivered. At it and after it `OutcomeUnknown`. |
| Many calls in one thread with replies of no handles, with failed deliveries, and with an endpoint that moves between arrival and delivery | Slots, memory, and queue counts return to the baseline after each call |
| Sixteen calls whose replies have arrived but wait for a page | A further call is accepted |
| Close, move, and end of the thread, before and after the reply arrives. A reply that comes before the caller sleeps, and one whose sender has ended. | Before arrival `OutcomeUnknown`, afterward the reply. Handles and slots return to the baseline. |
| The service end moves while a call waits | The new holder answers |
| Call, let it time out, send the late reply, then call again | The late reply never completes the second call and its handles are closed |
| Two replies to one call | The second is dropped |
| Sixteen abandoned calls | The next one gets `TooManyCalls`, and works again after a late reply arrives |
| More than 32,768 calls with one abandoned | The abandoned id is skipped when ids start again |
| A reply in the request direction | The client reports an unknown outcome |
| Endpoints in full queues, in a waiting reply, and in a destroyed endpoint | Nothing leaks, and `TransferBlocked` where stated |
| Old and new operations on each other's channels | `Unsupported` |
| The existing `ipc` checks of the old calls | Unchanged results |

The `shm` case counts shared memory through the boot counting service.
The readiness checks in `shm` and `shm-negative` still exercise old
channels. See [status](../status.md) for results. The `threads` case has
two threads of one process at one endpoint, which receive, wait, and call.
The `msg` and `msg-negative` cases exercise the ABI 1.5 operations and
channel lifetimes.
The `msg-call` case exercises the ABI 1.6 call through a ring-3 proxy.
It advances the ID counter to test wraparound without running 32,768
requests. It uses 15 abandoned entries and one arrived reply waiting for
a page to exercise the 16-entry limit. No case has 16 arrived replies at the
same time. The page tests simulate absence, refusal,
and unmap.

This record extends [ADR 0033](0033-kernel-abi-transition.md). It revisits
[0020](../archive/adr/0020-channels-and-first-service.md) and
[0021](../archive/adr/0021-multi-source-waits-endpoint-transfer-services.md).
