# ADR 0020: Channels, handle transfer, and the first user-space service

- Status: accepted (M17)
- Date: 2026-10-02

## Context

Until M17, processes could share nothing after `spawn`. The kernel hosted
every service: the VFS, FAT32, and the block driver, with networking
planned next. ARCHITECTURE §6 makes typed channels the control plane
between isolated components. Their messages carry versioned schemas and
can transfer handles only with delegation rights, and a protocol is
incomplete until its failure semantics are specified. The post-M16
revision put channel IPC ahead of networking, proven by one user-space
service.

The constraints from earlier milestones:
- `ObjectKind::Channel` (2) is reserved;
- the arena holds 64 objects, and each process's table 16 handles;
- destroying an object hands at most 18 children to the release chain
  (O3);
- syscalls are never preempted (S1);
- the scheduler evaluates blocked threads' wake conditions under its own
  lock, which comes after `OBJECTS` (A6);
- syscall buffers live on a 16 KiB ring-0 stack;
- programs have no heap.

## Decision

### Objects

**A channel is two endpoint objects** (`Object::Channel`), created
together by `channel()`. Each endpoint holds the queue of messages sent
*to* it, and the id of its peer.

**The peer link is not a reference.** Endpoints never keep each other
alive. The link is a generation-checked id, so once the peer is destroyed
the id goes stale, and that is how "peer closed" is detected. Destroying
an endpoint:
- releases the handles queued in it (at most `4 x 4 = 16`, inside the
  release chain's bound of 18, checked at compile time);
- wakes the peer's waiting receivers.

**Rights:** each endpoint `channel()` returns has `READ` (receive),
`WRITE` (send), and `DUPLICATE` (pass it to a process at `spawn`).

### Messages

- **Limits:** up to 256 bytes and 4 handles per message, and 4 messages
  queued per endpoint (`abi::channel`).
- **No allocation in send or receive:** the queues are allocated, fallibly,
  when the pair is created.
- **The queue** is a host-tested `no_std` library, `kernel/message-queue`.
  It checks everything before changing anything, and it can show the
  oldest message without taking it.

### Transfer

**Copy semantics, as at `spawn`.** A message lists handles as
`process::Grant` records (a handle and the rights the receiver gets).
- Each source handle needs `DUPLICATE` and every right it passes on, so
  rights never grow (rule 6, H4).
- The sender keeps its own handle. Closing it afterwards turns the copy
  into a move.
- The queued message owns one reference per handle (O1).
- `receive` moves those references into the receiver's table, all or
  nothing.
- *Rejected: move semantics in the kernel.* It would be a second
  delegation rule, and "send, then close" gives a move anyway.

**Channel endpoints cannot be sent** (`WrongKind`).
- An endpoint sitting in its own peer's queue, or in a longer cycle of
  queues, would keep itself alive forever.
- Refusing endpoints rules out every such cycle, because no other
  transferable kind holds references: console, file, and directory
  handles do not, and `Process` handles have no `DUPLICATE`.
- Endpoints travel only at `spawn`, from parent to child. A future
  milestone that needs to pass endpoints (for reply channels, say) must
  bring cycle handling with it.

### Syscalls (rule 9)

| Number | Call | Notes |
|---|---|---|
| 20 | `channel()` | Both handles in `rdx` (low half first). |
| 21 | `send(endpoint, bytes, length, grants, count)` | Needs `WRITE`. Never blocks. |
| 22 | `receive(endpoint, buffer, length, handles, count)` | Needs `READ`. Blocks. |

- **Validation order (U6):** the endpoint, then lengths and counts, then
  user memory, then each granted handle. Only then is any reference taken
  or anything queued.
- **`send` never blocks:**
  - a full queue is `Busy`;
  - a destroyed peer is the new error `PeerClosed` (18).
  - *Rejected: blocking sends.* A sender blocked on a full queue needs a
    second wake path and cancellation, and nothing needs it yet.
- **`receive` blocks** until a message arrives or the peer is gone.
  - Messages sent before the peer died are still delivered first; only an
    empty queue with no peer is `PeerClosed`.
  - A message larger than the buffer, or with more handles than the
    caller's handle slots, is `InvalidArgument`, and it stays queued.
  - So does one whose handles do not fit the caller's table
    (`OutOfMemory`).
  - It returns the byte count in the low half of `rdx` and the handle
    count in the high half, and writes the new handles as `u32`s.

### Waking

- **Registration:** a receiver records its scheduler slot in its endpoint's
  waiter mask and blocks (`Block::Message`).
- **Waking:** a send to that endpoint, or the destruction of its peer,
  sets the waiters' per-slot wake flags (atomics) and clears the mask, all
  under `OBJECTS`.
- **The scheduler** only reads and clears a flag. It never takes `OBJECTS`
  (A6).
- **No lost wake:** the receiver clears its flag before it registers, so a
  wake that comes between its check and its block is kept (S6).
- **Spurious wakes are harmless:** for example, the flag of a killed
  waiter's reused slot. `receive` re-checks its queue in a loop.

### The first service: `wcd`

- **What it does:** it counts the lines, words, and bytes of a file a
  client sends it.
- **How it is started:** its only grant (slot 0) is its endpoint. It has
  no console and no directory: its only authority is what clients send
  it.
- **Protocol, version 1:**
  - request: `[1, 1]` plus one file handle (`READ`);
  - reply: 26 bytes, `[1, status]` plus three little-endian `u64`s.
  - status 0 is success; otherwise it is an `AxiomError` code.
- **Lifetime:** it closes every handle it receives once it has answered.
  It ends with status 0 when its client is gone (`PeerClosed`), including
  a client that leaves before reading its reply.
- **`wc <path>`** is its client. It opens the file with `READ` and
  `DUPLICATE`, creates a channel, starts `/bin/wcd` with one endpoint
  (`READ` and `WRITE`, so the service cannot pass it on), sends the file
  with `READ` only, prints the answer, closes its endpoint, and waits for
  the service to exit.
- *Rejected: a long-lived service shared by several clients.* Without
  endpoint transfer, there is no way to hand each client a reply channel;
  without waiting on several channels, a service serves one channel. Both
  come with naming and discovery, later.

### `sh` passes `DUPLICATE` (amends ADR 0015)

`sh` now grants its children the console and the base directory with
`READ`, `WRITE`, and `DUPLICATE`, as `usermode` grants `sh` itself. A
program can therefore delegate what it was given to helpers and services
it starts, which is what `wc` does.
- Rights still never grow.
- A child can pass on only what it holds.
- The `Process` handle it gets back still has no `DUPLICATE`.

### Tests

- **`message-queue`:** host tests (FIFO order, refusals that change
  nothing, draining, a randomized model).
- **`ipc` (QEMU, 49 checks, through the syscall proxy):**
  - basics, refusals, and limits;
  - transfers (reduced rights, every refusal, a full receiver table);
  - `channel` with one free handle slot or one free arena slot;
  - two processes: a blocked receiver stays off the CPU, a message or the
    peer's death wakes it, queued messages are delivered before
    `PeerClosed`, and queued handles are released with their endpoint;
  - the service: answers, a bad request, a client that closes, leaves
    early, or faults, and the service's death waking its blocked client.

  Every count is back at its baseline.
- **`service` (interactive):** `wc` through `sh`, with the kernel's object
  counts the same before and after.

## Consequences

- **What now exists:** the kernel has its first IPC primitive and ABI;
  user processes can talk and pass capabilities after `spawn`; and one
  service runs in user space with no ambient authority.
- **Limits:**
  - no shared memory or rings;
  - no waiting on several sources at once;
  - no endpoint transfer, naming, or discovery;
  - small fixed message and queue sizes;
  - sends that fail with `Busy` instead of waiting.
- **Not yet a microkernel:** the VFS, FAT32, and the drivers are still
  kernel-resident. ARCHITECTURE's warning still applies. The post-M17
  revision decides how much of the network stack becomes a service.
