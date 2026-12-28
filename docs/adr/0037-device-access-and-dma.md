# ADR 0037: Device access and DMA ownership

- Status: accepted
- Date: 2026-12-28

## Decision

Give each driver only the device resources it owns. Keep ordinary drivers
in user space in the target. Kernel mechanisms mediate access to device
memory, interrupts, and DMA. Require evidence for the IOMMU DMA contract
before the ABI freeze, using VT-d under QEMU. See
[Axiom design](../DESIGN.md).

Keep shared modern VirtIO transport and split-queue validation in
`virtio-core`. Keep block and network policy in their own drivers.
Treat device memory separately from allocatable RAM. DMA buffers have an
explicit owner. Validate device-reported lengths, queue positions, and
descriptor ownership before using a completion. Reset on queue violations. Quiesce device access before reusing DMA buffers. Bound polling and
keep it out of interrupt handlers.

## Why and alternatives

Modern VirtIO gives the driver separate queue-part addresses and avoids the
legacy transport's physically contiguous queue requirement. A shared ring
implementation puts the completion checks in one place. Keeping ordinary
drivers privileged would enlarge the kernel's fault domain. The target's DMA isolation contract requires a separate test of the IOMMU.

## Consequences

Tests write to a separately attached data image. The prototype's block
write gate requires the data device's expected identity, and the runner
refuses to reuse the boot image as that fixture. A fresh firmware variable
store keeps UEFI variables off the test data volume. The device manager and
driver hosts must preserve single ownership during the service transition.
The shared transport and drivers remain host-testable.

## Until replaced

- The device manager and driver hosts replace kernel PCI discovery,
  permanent driver MMIO and DMA windows, and polled block completion.
- The network driver host replaces netd's kernel `NetDevice` raw-frame path and per-tick device polls with its ring-3 driver link.
- The ABI break removes the legacy driver path and the raw-frame calls after service cutover and DMA qualification.

## Evidence and history

Current device rules are D1–D6 and A6 in [Invariants](../invariants.md).
[`virtio-core`](../../drivers/virtio/core/src/tests.rs),
[`virtio-blk`](../../drivers/storage/virtio-blk/src/tests.rs), and
[`virtio-net`](../../drivers/network/virtio-net/src/tests.rs) have host
tests that also run under Miri. `block` and `net` in
[the QEMU runner](../../tools/test-serial.sh) exercise the current device
path, including failure and recovery. The target needs isolated DMA under
QEMU VT-d and evidence that buffers from a terminated driver are reused only after
its DMA access ends.

Restates the transport, ownership, and validation decisions from
[0016](../archive/adr/0016-pci-dma-and-virtio-block.md) and
[0022](../archive/adr/0022-virtio-net-and-the-frame-handle.md).
