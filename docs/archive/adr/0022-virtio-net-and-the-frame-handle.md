# ADR 0022: The VirtIO network device and its frame handle

- Status: accepted (M19)
- Date: 2026-10-03

## Context

The post-M17 revision decided that the network driver stays in the kernel,
like the block driver (ADR 0016), and that the protocol stack runs as a
user-space service (M20–M22). M19 therefore needs:
- a driver;
- a way to hand raw Ethernet frames to one user-space holder;
- a buffer and backpressure policy.

The constraints:
- there are no device interrupts (I1);
- the DMA window holds 256 pages, and the block driver uses 10;
- channel messages carry 256 bytes, too few for a 1,514-byte frame;
- the holder must be able to wait on the device beside its client channels
  (`wait_any`, ADR 0021).

## Decision

### A shared VirtIO core

`drivers/virtio/core` (`virtio-core`, a new `drivers/` area, added to
ARCHITECTURE §13 and the layout check together) holds what no device
owns:
- **The modern PCI transport:** reset, feature negotiation (with
  `VIRTIO_F_VERSION_1` required), queue setup, configuration reads that
  retry while the config generation changes, and notification.
- **A split virtqueue with several chains in flight:**
  - It allocates descriptors from its own free list.
  - It keeps each chain's links, length, and device-writable byte count in
    driver memory, and never reads the device-visible table back.
  - It validates every used element: the index may advance by at most the
    chains in flight, the element must name a chain in flight, and its
    length must not exceed what the device could write.
- **DMA accessors,** `unsafe` and documented with the page contract.

`virtio-blk` now runs on it, unchanged in behavior; all 12 of its host
tests pass as before. The kernel glue shared by both drivers (MMIO
regions, the capability walk, DMA pages) moved to
`kernel/src/devices/virtio.rs`.

### `virtio-net` (`drivers/network/virtio-net`)

- **Features:** it negotiates `VIRTIO_F_VERSION_1` and `VIRTIO_NET_F_MAC`
  only (no offloads, no mergeable buffers, no control queue), and refuses
  a device without a MAC.
- **Buffers:** 16 receive and 16 transmit buffers of 2 KiB, two per DMA
  page, plus a page per queue: 18 DMA pages, with both queues sized 16.
  Each frame is one descriptor holding the 12-byte `virtio_net_hdr` and
  the frame.
- **Ownership:** a buffer is always in exactly one place:
  - posted to the device;
  - holding a received frame not yet read;
  - free (transmit buffers only).
- **Receive validation:** the frame must be 14 to 1,514 bytes, and the
  header must show no offloads and one buffer (`num_buffers` 0 or 1). QEMU
  leaves `num_buffers` 0 without mergeable buffers, which M19 found in
  QEMU after a first, stricter version dropped every frame. A frame that
  fails is dropped and counted, and its buffer is re-posted at once.
- **Ring violations** (index, chain, length) reset the device, as in the
  block driver. Everything then fails until the device is re-initialized.

### Polling

There are no interrupts, so the device is polled whenever it is used:
- on `net_send` and `net_receive`;
- on every readiness check in `wait_any`.

A thread waiting in `wait_any` on a set that includes the device blocks
with a deadline of at most `POLL_TICKS` (1 tick), and polls again on each
wake. Frames are noticed within a tick; the cost is one switch-in per tick
while a thread waits on the device. Nothing polls in an interrupt handler.
*Rejected: a kernel task polling on timer ticks.* Kernel tasks run only
when the kernel thread's executor runs, which test kernels and long
syscalls do not guarantee.

### Backpressure

- **Receive:** unread frames hold receive buffers. While all 16 do, the
  device has nowhere to put new frames. QEMU queues them in its network
  layer and delivers them, in order, once buffers return. A device without
  such a queue drops them. The driver never overwrites an unread frame.
- **Transmit:** with every transmit buffer in flight, `net_send` is `Busy`,
  and the sender retries.

### The frame handle

- **A new object kind,** `NetDevice` (10). The kernel creates it at boot
  when a NIC is bound, keeps the only handle (`READ`, `WRITE`,
  `DUPLICATE`), and hands it out only by delegation. `usermode` and `sh`
  do not pass it. M20 starts the network service as a boot service holding
  it.
- **`net_send(device, frame, length)` (24):** needs `WRITE`; the frame is
  14 to 1,514 bytes, else `InvalidArgument`. Never blocks.
- **`net_receive(device, buffer, length)` (25):** needs `READ`; returns the
  frame's length, or 0 if none has arrived. A frame larger than `length`
  is `InvalidArgument` and stays. Never blocks.
- **`net_info(device, record)` (26):** needs `READ`; writes an
  `abi::net::Info` record (the MAC, then 2 reserved bytes).
- **`wait_any`** accepts the handle with `READ`. It is ready when a frame
  is waiting, or when the device has failed, so `net_receive` can report
  `Io`.
- **Copy cost:** each frame is copied twice, between the user buffer and a
  1,514-byte buffer on the ring-0 stack, and between that buffer and the
  DMA buffer. There is no shared memory yet.
- **Errors:** device failures are `Io`, and a full transmit pool is `Busy`.
- **Locking:** `NET` is taken alone, or after `OBJECTS` (readiness), never
  before it.

### Tests

- **Host tests:**
  - `virtio-core` (6): out-of-order completion, a full queue, every
    malformed case, wrap-around, size bounds;
  - `virtio-net` (10) against a simulated device: negotiation and posting,
    exact round trips, size checks, transmit exhaustion, receive
    exhaustion with the device holding frames, every bad-metadata case,
    ring violations and recovery, injected faults, a device without a MAC;
  - `virtio-blk` (12): unchanged.
- **`net` (QEMU, 28 checks)** against `netpeer` (ADR 0023):
  - the MAC;
  - exact echoes of short, minimum, and full-size frames;
  - every refusal;
  - `wait_any` on the device, beside a channel, and blocked until a frame
    sent through another process returns;
  - a 40-frame burst left unread filling exactly 16 buffers, then arriving
    whole and in order with nothing dropped;
  - an injected malformed completion failing the device (`Io`), then
    recovery.

  Every count is back at its baseline. The harness also checks the peer's
  log: the burst, the quit, and no stray frames from the guest.

## Consequences

- **What now exists:** a user program can exchange raw frames with a
  controlled peer, and M20 can build the stack as a service on the handle.
- **Limits:**
  - one NIC, polled;
  - 16 + 16 buffers;
  - two copies per frame;
  - no offloads, VLANs, or multiqueue;
  - a waiter on the device wakes every tick.
- **Not tested in QEMU:** oversized frames from the wire. Without mergeable
  buffers, QEMU queues a frame that fits no posted buffer instead of
  delivering it, which would stall reception. The driver's checks for such
  frames are host-tested.
- **Still kernel-resident:** the driver. Moving it to user space needs
  MMIO, DMA, and interrupt grants (ARCHITECTURE §11).
