# ADR 0016: PCI discovery, device memory, DMA, and the VirtIO block device

- Status: accepted (M13)
- Date: 2026-09-30

## Context

M14 and M15 put a FAT32 file system on a disk, so the kernel needs a block
device. That requires finding devices on PCI, mapping their registers, and
giving them memory for DMA. Until M13, kernel paging mapped only RAM frames
from the allocator, and interrupts came only through the legacy PIC
(ADR 0005). Drivers are meant to run as services eventually
(ARCHITECTURE §11), so this is kernel-resident scaffolding, like the VFS.

## Decision

**Transport: modern VirtIO 1.x over PCI** (`virtio-blk-pci` with
`disable-legacy=on`, device `1af4:1042`). Both pinned QEMU versions (11.1 on
macOS, 8.2 in CI) support it.
- Modern VirtIO configures through capability regions in a memory BAR,
  which needs MMIO mappings. M13's scope requires an MMIO mapping API
  anyway.
- Each queue part (descriptor table, available ring, used ring) gets its
  own address, so no physically contiguous allocation is needed. The
  driver puts all three in one page, at queue size 64.
- *Rejected: legacy/transitional VirtIO through an I/O-port BAR.* It needs
  no MMIO, but its queue must be physically contiguous across pages (3
  pages for QEMU's 256-entry queue). That would need a contiguous frame
  allocator, and the transport is deprecated.

**PCI discovery** (`system/device-manager/pci`, `no_std`, host-tested).
- Configuration space is reached through x86 configuration mechanism #1
  (ports `0xCF8`/`0xCFC`). That code is in `kernel/src/arch/x86_64/` and is
  the only configuration access, serialized by the `devices` lock.
- **Enumeration** scans 256 buses × 32 devices, plus functions 1–7 of
  multi-function devices, and stops at a 32-entry buffer.
- **BAR sizing** uses the write-ones probe with decoding disabled, and
  restores both the BAR and the command register.
- **Capability walks** follow at most 48 entries, through dword-aligned
  pointers at or past `0x40`, so a cyclic or wild list ends instead of
  looping.

**Device memory (D1)** (`kernel/src/memory/mmio.rs`).
- BARs are mapped uncached (PCD+PWT), writable, and no-execute into a 64 MiB
  window under level-4 entry 510, 2 GiB in. Mappings are permanent, like
  the heap, since kernel paging only adds mappings.
- **Never RAM:** a range that overlaps a `Usable` or `Bootloader` region of
  the memory map is refused, so device memory never comes from, or goes to,
  the frame allocator.
- **No stray accesses:** register access goes through `MmioRegion`, which
  bounds-checks and aligns every access. An out-of-range access reads as
  all-ones and writes nothing.
- The driver maps only the BARs its VirtIO capabilities name, and checks
  that each region lies inside its BAR.

**DMA memory (D2)** (`kernel/src/memory/dma.rs`).
- A DMA page is a zeroed RAM frame from the allocator, mapped into a 1 MiB
  window, 3 GiB in.
- **No alias exposure:** the driver gets that window address and the frame's
  physical address, never the physical-memory alias.
- **Permanent and driver-owned:** the block driver takes 10 pages at boot
  (queue, header and status, and 8 data bounce pages) and keeps them. They
  count in `frames_in_use`.
- **Bounce buffers:** callers' buffers are copied through them, so the
  device only ever touches driver-owned memory.

**The driver** (`drivers/storage/virtio-blk`, `no_std`, host-tested against
a simulated device).
- **Negotiation:** requires `VIRTIO_F_VERSION_1`, and accepts only
  `VIRTIO_BLK_F_FLUSH` and `VIRTIO_BLK_F_RO` besides it.
- **Requests:** one in flight at a time, as a chain of header, one
  descriptor per data page, and the status byte. A transfer is at most 64
  sectors.
- **Range checks come first:** a bad range or length is refused before the
  device sees anything.
- **Completions are untrusted (D3):**
  - the used index must advance by exactly 1;
  - the element must name the chain;
  - the reported length must be at least 1 and at most what the device was
    allowed to write, and exactly that on success;
  - the status byte must be `OK`, `IOERR`, or `UNSUPP`.

  `IOERR` and `UNSUPP` fail the request but leave the device usable.
- **Reset on doubt:** anything else, or a timeout, resets the device, which
  stops all DMA. The driver then refuses requests until it is
  re-initialized.

**Completion: bounded polling, no interrupts (D4).**
- A request waits at most 100 timer ticks (1 s), with a poll-count backstop
  in case ticks stop. The PIC cannot deliver MSI, and INTx routing through
  the legacy PIC is not worth building. Device interrupts would need a
  dedicated APIC/IOAPIC step, which no milestone has planned.
- The block lock is held for the whole request. No interrupt handler takes
  it, and it is never held across a context switch.
- **Boot order:** requests are polled against ticks, so `devices::init`
  runs after the timer starts.

**Never the boot disk (D5).**
- The driver binds only `1af4:1042`, and only the first one. The boot image
  sits on QEMU q35's AHCI controller, which is never bound.
- **Write gate:** writes require the device ID to be exactly `axiom-data`.
  That is the serial the runners give the data disk; any other device is
  read-only to the kernel.
- **Runners:** they create a fresh disk for every run, at a path that is
  refused if it is the boot image.

**Data disk** (`tools/mkdatadisk`). A deterministic 1 MiB fixture:
- a header in sector 0;
- a distinct pattern in every data sector;
- 16 zeroed scratch sectors at the end, for write tests.

Its `no_std` library is the fixture's single description, shared with the
kernel's `block` test case. M14 replaces it with a FAT32 image built the
same way.

**Kernel interface.** There are no syscalls. `devices::block` serves
`read`, `write`, `flush`, and `reinitialize` to kernel code; M14's file
system will be its first user. The kernel shell gains `devices` (PCI
functions, block state, MMIO and DMA page counts) and `sector <n>` (a
read-only peek).

## Consequences

- A request stalls the calling kernel context for up to 1 s. M14 must not
  make block requests while holding the `FS` lock or from a syscall without
  accounting for this (S1).
- **Limits:** one block device, one request in flight, 64-sector transfers,
  and no interrupts.
- Partitions, a general driver framework, hotplug, IOMMU isolation, and real
  hardware are out of scope.
- The DMA and MMIO windows are permanent and bounded: 256 DMA pages, and
  16,384 MMIO pages.
