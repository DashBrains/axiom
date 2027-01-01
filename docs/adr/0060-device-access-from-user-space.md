# ADR 0060: Device access from user space

- Status: accepted
- Date: 2026-12-30

## Decision and scope

A program can drive a PCI device. The kernel gives the device to one process, maps its registers,
pins memory for it, delivers its interrupts, and opens its I/O ports. The kernel keeps configuration
space, the interrupt tables, and the reset.

When the driver ends, the kernel stops and resets the device before the pinned memory is used again.

**Without an IOMMU, a driver is trusted with the whole machine.** See
[Trust](#trust-without-an-iommu).

| Part | State |
| --- | --- |
| The registry with its owners, the checks of groups, pages, and ports, the ranges of the firmware tables, the steps of a confirmed reset | Decided here and built. The kernel's own drivers use the registry. |
| The devices root and the device objects, `device_info`, `device_assign`, `device_wait`, the first reset, the stuck state and its second try, the last handle | Built. Only test images hand out the root. |
| `device_start`, `device_stop`, `device_config_read`, the teardown, bus mastering off at a restart | Built. `device_start` turns on memory decoding, I/O decoding if [all ports are safe](#groups), MSI-X with every entry masked, and bus mastering. |
| `device_memory`, uncached mappings of registers, and their withdrawal | Built, with the number 91 in ABI version 1.15. |
| Interrupt objects for the entries of a device's MSI-X table, the mask in the handler, and vectors in reuse | Built, with the numbers 94 and 95 in ABI version 1.17. Wait sets take interrupts and devices since version 1.19. |
| `device_pin`, and the release of the pins in the teardown | Built, with the number 93 in ABI version 1.18 |
| A driver outside the kernel for a disk, its client, and the measurement | Built for a test case, see [The first driver](#the-first-driver) |
| Direct I/O BARs and mediated serial input | Built in ABI 1.23. Call 92 opens an I/O BAR, and call 96 reads the serial input row. Test images alone hand out the serial input grant. |
| Translation, interrupt remapping, and the hardware fence | Later, with the IOMMU work |
| Guards, and the charge for pinned memory | Later, with revocation domains and with jobs and quotas |
| The assignment record in the audit | Later, with the event log and audit |
| Choosing drivers and restarting them | Later, with the device manager in the Service boundary stage |
| Plain MSI, level lines, other resets, configuration writes | Later, with the first driver that needs each |
| All of this on ARM64 | Later, with ARM64 user mode in the Service boundary stage |

Every device has one owner, the kernel or one driver process. The kernel's own disk and network
drivers stay as they are.

## Terms

| Term | Meaning |
| --- | --- |
| Group | The functions that are given out together |
| Registry | The kernel's list of all functions, with the owner and the saved settings of each |
| Device address | The number a driver writes into its device to name a pinned page |
| Confirmed reset | A reset after which the device shows a change that only the reset can make |
| Stuck | The device did not confirm a reset, and no IOMMU stands in its way. |

## Objects and rights

| Kind | Value | Rights | Notes |
| --- | --- | --- | --- |
| Devices root | 30 | `READ` lists, `ADMIN` assigns, `DUPLICATE`, `TRANSFER` | The `devices` grant of [ADR 0051](0051-system-manifest-and-settings.md) |
| Device | 31 | `READ` information and state, `WRITE` start and use, `ADMIN` stop, `DUPLICATE`, `TRANSFER` | One group, for one use |
| Interrupt | 32 | `READ` waits | Cannot be copied or sent |
| Mediated ports | 33 | `READ` reads and takes the interrupt, `DUPLICATE`, `TRANSFER` | A fixed set of rows, see [Ports](#ports) |
| Memory, kind 4 of [ADR 0045](0045-memory-objects-and-user-copy.md) | 3 | `READ`, `WRITE` | A register range. Cannot be copied or sent. |

A pin is not an object. It belongs to the device, so it cannot outlive the reset or be closed early.

**Who gets the root.** At boot the kernel gives the first user process one handle to the root and
one to the serial input, each with all its rights. That process keeps both, so it can give them out
again when a service restarts. The device manager gets a copy of the root with `READ` and `ADMIN`
only. Until those services exist, only test images hand them out.

**One use.** A device object goes from assignment to its end once. A restart is a new
`device_assign`. So a handle from an earlier driver never reaches the device of a later one.

| State | Value | Meaning |
| --- | --- | --- |
| Free | 1 | Only in the list of the root |
| Kernel | 2 | A kernel driver or the kernel itself owns it. |
| Preparing | 3 | Assigned. The kernel resets it. |
| Ready | 4 | Reset, no driver yet |
| Running | 5 | It has a driver. |
| Stopping | 6 | It will end. The [teardown](#teardown) or the first reset runs. |
| Ended | 7 | This object holds nothing any more and can do nothing. |
| Stuck | 8 | Out of use, and its memory with it |

**The driver.** `device_start` makes the caller the driver. Only that process can use the device
after that. A second process with a handle can read its state and, with `ADMIN`, stop it. The guards
of the handle that starts the device are the ones that end it.

### Who holds what

| Holder | Holds |
| --- | --- |
| A handle, in a table or in a queued message | One reference to the device object |
| The teardown or the first reset, once the last handle has gone | That last reference, until the device is ended or stuck |
| A register object or an interrupt object | The identity of the device object, and no reference |
| The registry entry of the group | One reference to the memory object of each pin, the vectors, and the identities of the device object and of the driver |
| A process | Its open port ranges, each with the identity of its device object |

- **No circle.** The device object points to no process and no process is kept alive by it. An
  identity has a generation, so an old one never finds a new object.
- **The last handle.** Its reference is not dropped. It moves to the teardown. (That of a process is
  dropped, because the reaper takes one of its own.) A ready, ended, or stuck object loses it at once, because no step is left to
  run and the registry holds the pins. So a device in a dropped message adds nothing to the release
  list of [ADR 0059](0059-threads-thread-local-storage-and-vector-state.md), and that list keeps its
  bound.
- **A closed interrupt handle** masks its entry, if the device still runs under the same identity,
  and does nothing else. A sibling that waits with it gets `InvalidHandle`, as in every other wait.
  The mask is written in the hold that frees the object, so it never hits a newer one. The vector stays with the entry until the release step. `interrupt_create` for that
  entry takes the same vector again and starts with count, acknowledgment, and flag at 0. So a
  driver cannot use up vectors, and closing an old handle cannot reach a new owner. A message that
  was on its way at the close can count once for the next object of the same entry, as a hint.
- **A closed register handle** changes nothing while a mapping exists, as for all memory.

### Groups

A group is the unit of assignment, because functions that the hardware cannot tell apart must not
have two owners. Linux [uses the same unit](https://docs.kernel.org/driver-api/vfio.html).

Without an IOMMU nothing separates any two devices. The kernel still uses the smallest group that an
IOMMU could later demand: **all functions with one bus and device number**. In this version it
refuses a device number whose multi-function bit is set, so each group has one function. The calls
take a function index, so the IOMMU work can make groups larger.

These checks use the values that the registry saved at boot, so a second try after a failed reset
passes them. `device_assign` also refuses:

- every function without header type 0,
- by class code: 05 memory controllers, 06 bridges, 08 system peripherals except 08 05, 0B
  processors, and 0C 05 system management buses,
- functions without a [reset](#reset) the kernel can confirm, without MSI-X, or not in power state
  D0,
- functions with a memory BAR, or an enabled expansion ROM, that has a size and no address, that was
  not measured, or that overlaps a range of another function,
- **everything, if the scan of the bus was cut** because the registry was full. The kernel then does
  not know who shares a page or a device number. The boot log says so. The registry has room for 128
  functions.

**Why one bad BAR refuses the whole function.** The command register has one bit for all memory BARs
of a function, and `device_start` turns it on. A BAR that the firmware left at 0 would then answer
there, and one that overlaps another function would answer in its place, which can be the disk of the
kernel. The check of each page comes too late for that, because the device answers before the driver
asks for a page. If the ranges of any other function are not known, an overlap cannot be ruled out,
so this refuses too. Such a function would get no page and no port anyway.

I/O BARs have one bit as well. If one of them has a size and no address, was not measured, or overlaps
the ports of another function, `device_start` leaves I/O decoding off, and the function is given out.
Its driver can still use the memory BARs. The surveys do not change after the boot, so `device_assign`
decides both, and `device_start` only writes the result.

A function that has an owner is `Busy`, before any of these checks. The kernel owns the disk and
the network card that it drives, and the function whose BAR holds the boot screen, so nobody can
reset the panic screen. A reset owns its function too, from its start to its end.

## Registers

`device_memory` makes a memory object of kind 4 for whole pages of one memory BAR. The driver maps
it with `address_space_map`.

- **Only into the driver's own address space.** Another one is `AccessDenied`.
- **Uncached, always**, also for a prefetchable BAR. Write-combining stays reserved.
- **Never executable**, never a buffer of a system call, and never pinned. `memory_info` shows 0
  committed bytes. A register is also no word for `atomic_wait` and `atomic_wake`, as [ADR
  0061](0061-atomic-waits-wait-sets-timers-and-clocks.md#failures) says. A private wake still looks
  at no mapping and finds nobody there.
- **The kernel does not move a BAR.** One that does not start on a page, or that lies above the
  physical addresses of the CPU even in part, is refused with `Unsupported`. A function with one that
  the firmware left without an address is [not given out](#groups) at all.
- **The kernel's own mapping of physical memory is cached** and can cover the same registers. No
  instruction of the kernel uses it for them, but a CPU can read ahead through a cached mapping. As
  [ADR 0055](0055-x86-64-interrupts-and-acpi.md) does for the kernel's drivers, this relies on
  the memory type registers of the CPU, in which the firmware marks device ranges as uncached.
  Registers outside of such ranges are not safe on real hardware until the kernel has a mapping of
  physical memory without device ranges.

The device manager hands out a device and never a BAR, so it cannot give away a wrong range. The
kernel checks each page before it makes the object:

| Page | Result |
| --- | --- |
| Holds a part of the MSI-X table or its pending bits | `AccessDenied` |
| Holds a part of a BAR of another function, bridges included, or of an enabled expansion ROM | `Unsupported` |
| Overlaps RAM, firmware memory, the screen, memory-mapped configuration space, or an interrupt controller | `Unsupported` |
| Overlaps device memory or another reserved range of the firmware's memory map that does not contain the whole BAR, up to the end of its last page | `Unsupported` |
| Behind the end of the BAR, in its last page | Allowed if no row above applies |

Configuration space comes from the MCFG table and the interrupt controllers from the MADT. If a
table is there but cannot be read, or if there are two MCFG tables, every register range is
`Unsupported`.

**Reserved ranges.** Some firmware reports the whole window that holds the BARs of all devices as
reserved, as a [Lenovo laptop does](https://lkml.indiana.edu/2110.0/06876.html). A reserved range
around the whole BAR therefore refuses nothing. One that cuts into the BAR or into its last page is
something else in that page. The consequence is that a BAR which the firmware itself uses while the
system runs is not found by this row.

**Lengths.** The kernel measures every BAR once, at boot, with the decoding of its function off. If
the ranges of one function are not known, no other function is given out. That is so for
a function that names its ranges in an Enhanced Allocation capability, for a host bridge with a BAR
in use, and for registers that the function answers to although its decoding should be off. Two
limits remain:

- Firmware that works from system management mode can use a controller in the moment in which its
  decoding is off, for example for a USB keyboard. The kernel cannot prevent that. Every measurement
  of a BAR has this risk.
- The size of a resizable BAR is set in the part of configuration space that the kernel does not
  reach. A reset can bring back another size, and the kernel then keeps the old length. If the new
  size is smaller, the kernel gives out pages that the device does not answer to. If it is larger,
  the old address may not fit, and the reset fails. A later step can measure again after the reset.

**What a mapped register can do.** It can do everything the device can do. A driver can start DMA to
any address, make the device flood the bus, or read a register that never answers. On some machines
a bad access is a fatal machine error. The page checks keep a driver away from the registers of
other devices. They do not limit its own device.

## Configuration space

A driver reads the first 256 bytes of its own function, aligned, 1, 2, or 4 bytes at a time. It
cannot write any of it. The kernel changes these fields as part of other calls:

| Field | Changed by |
| --- | --- |
| Memory and I/O decoding, bus mastering | `device_start`, reset, teardown |
| MSI-X control | `device_start` turns it on with every entry masked, before bus mastering, because a message is a write to memory. Reset, teardown. |
| Address, data, and mask of one table entry | `interrupt_create`, interrupt delivery, `interrupt_wait`, close, teardown |
| BARs, cache line size, device control | Written back after every confirmed reset, with No Snoop and Relaxed Ordering off |
| INTx Disable | Always set |
| Power state | Not changed |

**Why no write call.** The first driver needs none, and a list of safe fields is hard to get right.
VirtIO's capability of type 5 is [a window into any
BAR](https://docs.oasis-open.org/virtio/virtio/v1.3/virtio-v1.3.html), so a write to a vendor
capability would reach the MSI-X table past the page check. A later call can add single fields by
name.

## Memory for the device

`device_pin` pins whole pages of a memory object and writes one device address for each page.

- **The device address is opaque.** A driver only adds an offset within the page. Neighboring pages
  may have addresses that are not neighbors. Without an IOMMU the value is the physical address, so
  a driver can learn that. With one it is not. The contract is the same.
- **A driver checks the width.** If its device cannot take 64 address bits, it checks each address.
- **Only anonymous memory.** Its pages are present and fixed. Every other kind is `Unsupported`.
- **Rights.** Device reads need `READ` on the memory handle, device writes need `WRITE`. Without an
  IOMMU the hardware enforces neither.
- **Whole pages.** The kernel does not round, because the device would reach the rest of the page.
- **Coherent.** On x86-64 devices see the CPU's caches. The flag in `DeviceInfo` says so. A driver
  still orders its writes as its device asks.
- **Guards.** The rule of [ADR 0049](0049-revocation-domains.md#devices) applies once guards exist.

| Event | Effect on the pin |
| --- | --- |
| The driver unmaps or protects the range, or closes the memory handle | None. The pin holds a reference to the object. |
| The driver ends, or the device is stopped | Released by the last step of the teardown |
| The reset is not confirmed | None. The device is stuck, and the pin stays until a later reset is confirmed, also if no handle is left. |
| The machine restarts or powers off | On reboot the kernel stops the other CPUs, then turns bus mastering off for every assigned device. It reads the registry's published decision without taking `PCI`. It leaves a device alone in its reset silence since the first step already turned bus mastering off. |

**There is no unpin call yet.** Without an IOMMU the kernel cannot check that the device has
finished with one buffer, only that the whole device is reset. A driver pins its buffers once and
uses them again. The IOMMU work can add the call, because it can take a translation away.

**Limits**, which are not part of the interface: 32 pins for each device, 512 pages for each pin,
4,096 pages for each device. The jobs work replaces the last one with a charge. A page counts once
for each pin that has it, so a page in two pins counts twice, in `DeviceInfo` too. A pin of more than
512 pages is `InvalidArgument`, like any other number that is not accepted. Whoever pins 32 times or
4,096 pages gets `OutOfMemory` for the next pin.

**A pin keeps the whole object.** Its reference is one to the memory object, so a pin of one page keeps
all frames of that object, even if every handle and mapping has gone. A driver takes an object of its own
for what it gives to a device.

## Interrupts

### The contract

Each interrupt object has a count of deliveries that starts at 0 and only grows.

`interrupt_wait(interrupt, seen, deadline)` acknowledges every delivery up to `seen`. Then it waits
until the count is above `seen` and returns the count.

```text
seen = 0
loop:
    seen = interrupt_wait(interrupt, seen, deadline)
    handle everything the device has finished
```

**No interrupt is lost between the check and the wait.** One that arrives while the driver works
raises the count above `seen`, so the next wait returns at once. In the terms of [ADR
0059](0059-threads-thread-local-storage-and-vector-state.md#one-form-for-every-wait) the count is a
condition, like input and time. The park and the scheduler check it with interrupts masked, and it
sets no wake flag.

**A result is a hint.** One delivery can stand for several events, and a delivery can come without
an event. The driver looks at its device each time.

**A wait set** reports an interrupt while its count is above the last acknowledgment, and once its device
is not running any more ([ADR 0061](0061-atomic-waits-wait-sets-timers-and-clocks.md#interrupts)). A call with
a deadline of 0 then acknowledges. If nothing new has come it returns `TimedOut`, and the acknowledgment
still holds. This is a normal result.

### Delivery and masking

**MSI-X.** The handler counts each delivery and masks the entry at the second one without an
acknowledgment.

- **One step.** The acknowledged count, the masked flag, and the mask word change together with
  interrupts masked, in the handler and in every call. System calls run with interrupts on, so on
  one CPU too the handler could otherwise come between the flag and the word, and the entry would
  stay masked for good.
- **Unmask only when caught up.** The call unmasks if the entry is masked and `seen` equals the
  count. An older `seen` returns at once and leaves the mask alone.
- **The handler reads nothing from a device.** It writes a mask word that `interrupt_create` read at
  setup, through the mapping of the registry. The first step of the teardown takes that word away
  from the handler, which then only counts, because the table stops answering soon after.
- **Storm.** A source delivers two interrupts for each acknowledgment, and those that were on their
  way when the handler wrote the mask. The write is not read back, so that can be a few.
- **A driver that never acknowledges** stops only its own source. An event that arrives while the
  entry is masked sets its pending bit and is delivered after the unmask.

**Serial input** counts and has no mask. The line is an edge, and none follows until the port has
been emptied. See [The serial port](#the-serial-port).

**Plain MSI** can lack mask bits, so a storm there has to end with the messages turned off and an
error from the wait. **A level line** has to be masked at the interrupt controller on delivery, has
one owner, and needs its route from the firmware's AML. Neither is built.

**Latency.** A device interrupt does not take the CPU from a program in ring 3. The waiting thread
gets its turn at the next tick, 10 ms at most for each busy thread before it. An idle machine wakes
at once.

One interrupt has one waiting thread or one entry in a wait set. A second one gets `Busy`, and so does
a wait beside an entry. Several threads can wait on that set.

### Vectors

[ADR 0055](0055-x86-64-interrupts-and-acpi.md) keeps a vector with its source until the next boot
and leaves reuse to this record. Now it comes back in the release step of the teardown, and only if
the local interrupt controller shows it neither pending nor in service. The configuration read of
the fence orders the message's memory write, but not the moment at which the CPU has taken the
interrupt. If one is still there, the device keeps that vector and its state until the kernel thread
comes again. Interrupts are on between its turns, so the CPU has taken the message by then.

**A stray message on a vector that was used once** is counted and does not stop the kernel. A new
owner then sees one hint too many, which the contract allows. A vector that was never bound still
stops the kernel. The kernel takes one that was never bound first, and then the vector that has been
free longest. If `interrupt_create` fails after it has taken a vector, the vector counts as never
taken, because the device could not use it: the entry was masked before the first word of the message
was written. The kernel reads the mask back first, and if the device has not kept it, writes no word. A
stuck device keeps its vectors. A device has at most 8.

The handler and the calls share a lock for each source. They always take it with interrupts
masked and take no lock inside it. The handler raises the count and wakes an idle scheduler
CPU as specified in [ADR 0062](0062-several-cpus.md). The boot CPU is the only scheduler
CPU and the destination for device interrupts. It checks its controller before a vector is free.
Wait rounds read the assignment identity and state from one atomic value before looking at
the source. The kernel thread reads reset deadlines without taking `PCI`.

## Ports

| | Direct | Mediated |
| --- | --- | --- |
| Use | The I/O BARs of an assigned device | A shared or dangerous register that one program needs |
| Way | The I/O permission bitmap of the TSS | One system call for each access |
| Cost of a read under QEMU's emulation | 1 | About 9 |
| Check | By the CPU, for each port | By the kernel, for each row |

The ratio is no figure for hardware.

### Direct

`device_ports` opens one I/O BAR for the driver and returns its first port. It returns `Unsupported`
for a BAR that starts below 0x1000, has more than 256 ports, ends above 0xFFFF, or overlaps an I/O
BAR of another function, a bridge included, or a port block that the firmware's FADT names. The
blocks are those for power management, general events, the system command, and the reset. If the
FADT is missing or cannot be read, or if there are two, no BAR opens.

Each CPU has one bitmap of 8,192 bytes and the closing byte of ones that [the manual asks
for](https://cdrdv2-public.intel.com/929351/253665-093-sdm-vol-1.pdf). The segment limit of the TSS
includes them. The CPU caches the limit when it loads the task register. When a CPU has no ports
open, the kernel puts the bitmap offset past that limit. At 256 aligned ports a change writes 32
bitmap bytes. A process has at most 8 ranges.

The process holds up to eight grants. The scheduler keeps a range copy
in each started thread's slot. In the same object hold, a grant change
updates the copies and hints of the slots whose full process identity
matches the driver. After `device_ports` publishes a grant, it confirms
with the CPUs that have or are loading the driver's root. A CPU closes
its bitmap when it answers or switches away from the process. Its return
to user mode installs the ranges in its claimed slot.

The first step of teardown removes this device's ranges and closes the
running CPU's bitmap in the same object hold. `device_stop` and an explicit
`close` of the last device handle confirm withdrawal with peers before
returning, after releasing the object and PCI locks. For a dropped message
or an ended driver, the kernel thread confirms withdrawal before reset.
A driver can still use its other devices after its next return to user mode.
Ring 3 keeps IOPL at zero, and the CPU checks every byte covered by an I/O
instruction. A permission failure raises a contained protection fault.
[ADR 0062](0062-several-cpus.md#direct-ports) describes the bitmap handoff.

### Never given out

Direct access never includes a port below 0x1000. This covers the DMA controller, the interrupt
controllers, the timer, the keyboard controller, the CMOS clock, the reset ports 0x92 and 0xCF9,
configuration space at 0xCF8 to 0xCFF, the serial port, and QEMU's `fw_cfg`, which can write memory.
A program that needs one of these needs a row in the mediated table.

### Mediated

The table is part of the kernel and closed. A row is an operation with a meaning and not a register,
so it is the same on every machine. The numbers of later rows are free.

| Set | Row | Value |
| --- | --- | --- |
| Serial input | 0, take the next received byte | Bits 0 to 7 the byte, bit 8 a byte was there, bit 9 bytes were lost before it, bit 10 parity error, bit 11 framing error, bit 12 break. 0 if there is none. |

The kernel reads the status and the byte in one step with interrupts masked. Its own output reads
the same status, which clears the error bits in the hardware. While the driver owns input, the
output preserves any errors it observes for the next byte. A read that finds the receiver empty
leaves those saved errors for the next byte. Claiming or returning the receiver clears the saved
errors. A claim also discards hardware error bits if the receiver is empty. If a byte is waiting,
it keeps the status read with that byte.

**The clock and the keyboard controller have no row yet.** Both need writes that the kernel checks
by value. The index port of the clock also holds the bit that masks the NMI, and one command of the
keyboard controller resets the machine. Their services bring the rows and a
[`port_write`](#open-decisions).

### The serial port

This answers the open question of [ADR 0044](0044-kernel-abi-version-and-entry-library.md). The
kernel keeps the output and the line settings. One program at a time owns the input.
[ADR 0062](0062-several-cpus.md#serial-receiver-before-secondary-scheduling)
defines the receiver lock used by the handoff, the interrupt, and output status
polling. The boot CPU still takes COM1 interrupts.

1. `interrupt_create` on the grant moves the input from the kernel to the caller. While that
   interrupt object exists, a second `interrupt_create` is `AlreadyExists`, and `port_read` refuses
   every other process. So copies of the grant exist for a restart, and there is still one owner.
2. The kernel's handler then only counts and takes no byte. Bytes that the kernel had already read
   stay with the old console calls. If a byte is waiting at the takeover, the kernel counts one
   delivery so the first wait can see it.
3. The program takes bytes until there is none. Then it waits with the count it had **before** it
   started.
4. When the interrupt object goes, also with its process, the kernel takes the input back and
   empties the receiver into its own buffer once, in the hold that frees the object and with
   interrupts masked. Otherwise an unread byte would keep the line high, no new edge would come, and
   the input would be dead. The drain takes at most 32 bytes. If the receiver still has data because
   more arrived during the drain, the kernel re-arms the receive edge. A full console ring may drop
   a byte while the drain continues. After publishing bytes and releasing the
   receiver lock, the return wakes the kernel executor and an idle CPU.

The port has a buffer of 16 bytes. At 38,400 baud it fills in about 4 ms, which is less than one
tick. On real hardware a busy machine can lose pasted input. Bit 9 shows it.

## Reset

The kernel accepts one method now: a function-level reset, announced in the PCI Express capability
or in the capability for conventional devices. It resets one function and nothing beside it.

1. Turn off bus mastering and decoding. Read the command register back.
2. **Set the witness.** Write the saved BARs, and turn MSI-X on with the function mask set. Read
   both back.
3. Wait until the device reports no pending transactions, for about 1 second at most. Go on in any
   case.
4. Start the reset and leave the device alone for at least 100 ms. That is 12 ticks, because the
   first one can be nearly over and the tick can run slightly fast.
5. Read the vendor and device ID until it is the expected one, for about 1 second at most. Both
   limits are 103 ticks, so that a tick that runs 1% fast does not cut the second short.
6. **Confirm.** The BAR with the MSI-X table reads address 0, MSI-X is off, and the command register
   has no decoding and no bus mastering. Only the reset can have made the first two changes.
7. Write the saved BARs and settings back, with decoding and bus mastering off.

The command register alone proves nothing, because step 1 has cleared it. If step 2 does not read
back, there is no witness, and the reset counts as not confirmed. A function whose BAR for the table
has no address is `Unsupported` from the start. Each limit ends with one more look after it, because
the kernel thread can come late.

The same steps run before a device is ready, so a driver never gets one that still works for the
firmware or for an earlier driver. If this first reset is not confirmed, the device is stuck without
any pins.

**A limit of the hardware.** Some root ports repeat a configuration read by themselves while a
device is still starting. The CPU then stands still inside step 5, and no count of ticks ends that.

A device without this reset is `Unsupported`. A reset through a register of the device, as VirtIO
and AHCI have, needs code for that class in the kernel. A later record can add one.

## Teardown

It starts when one of these happens first: `device_stop`, the last thread of the driver has stopped,
the last handle to the device goes, or a guard of the starting handle dies. The registry entry owns
the steps, in the order of ADR 0049.

| Step | What | Bound |
| --- | --- | --- |
| 1 Close | In one hold: the state becomes stopping, every call that uses the device fails, waiting threads wake, sources are masked and flagged, ports are closed, and bus mastering goes off. | One hold |
| 2 Withdraw | Remove the driver's register mappings, with the steps of ADR 0045. | One turn for each 512 pages, after the end of a change that had begun |
| 3 Stop | Steps 1 to 3 of the reset | 1 s |
| 4 Reset | Steps 4 to 7 of the reset | 1.12 s |
| 5 Fence | Read configuration space once more. All earlier writes of the device are in memory when the answer arrives. With an IOMMU: remove the translations, invalidate, and drain, also if step 4 failed. | One access now. The IOMMU work sets its own. |
| 6 Release | Give back the pins, one reference in each hold, until the tick count has changed. The next turn goes on. Then the vectors come back, and the state becomes ended. | 32 references |

**Memory is used again only after step 5.** A device can still write while the kernel stops it. In
QEMU a read that was under way landed in its buffer during the stop or the reset.

**What step 2 leaves.** A withdrawn range is reserved, as after an unmap that asks for it. The kernel
never chooses an address in it. A mapping gets it only if the program unmaps it first, or names the
address and asks for a reserved range. So a thread that still uses a register faults, unless its own
program has put something else there. Each of these ranges keeps its place among the 256 of the
address space until the program unmaps it. The device answers to its addresses until step 3, because
a sibling can use a register until its page is gone.

**Step 2 and other changes.** A sibling can be in the middle of a map or a protect of a register
range. The withdrawal then looks again in its next turn, and step 3 does not start before. From step
1 on, a new map or protect of a register range of this device is `NotFound`, so nothing can overtake
the withdrawal or hold it up for long. An address space counts as withdrawn once it is gone or once
the last thread of its process has stopped. The mark that ends a process is not enough.

**Preparing.** A stop, or the end of the last handle, while the first reset runs lets that reset
finish. The device then ends, or is stuck, without becoming ready. A second reset never starts
inside the 100 ms of the first. A device that is ready but was never started ends at once.

**The kernel thread runs the steps** and never sleeps in one. A device that waits for a tick is no
work, so an idle CPU sleeps until then. In each turn the ends of processes come first. Then each
device gets one short step, one after another, so a slow device holds up neither.

**Marks.** The teardown needs no thread of the driver. Threads in `interrupt_wait` leave like those
in every other wait. If `device_stop` starts it, a sibling that still uses a register or a port
faults, which ends the process.

**How long it takes.** An idle machine needs about 0.13 s for a device that answers. The limits of
steps 3 and 4 add up to 2.1 s. On top come the turns of the kernel thread, up to 320 ms each beside
32 busy threads. Only step 2 can need many of them: for a live driver that has mapped the whole
range of 1 GiB, the worst case is about 490 s, because a protect that had begun takes two passes
before the withdrawal takes its own. The memory is safe all that time, because the pins hold it and
bus mastering is off.

**`close` confirms port withdrawal.** The last device handle waits for the CPUs
before returning. Reset and release of its pins continue on the kernel thread.
When the last handle to a process goes, `close` returns
after threads, handles, and mappings are gone, as ADR 0059 says. Frames that a device holds follow
later. `device_wait` tells when, unless the device is stuck. `wait` and
everyone who watches the process see its end after the same teardown ([ADR
0063](0063-delegated-process-control.md)), so this holds for them too.

### A device that does not confirm

Without an IOMMU the device is stuck. The registry keeps its pins and vectors, with or without a
handle, and the kernel log names the device. The end of the process does not wait for it.

The object stays stuck until a second try takes over what it holds. `device_assign` for a stuck
device makes a new object, which has the pins and vectors from that hold on, and repeats steps 3 to
5. The old object then reads ended with 0 pinned bytes. If the reset is confirmed now, the pins and
vectors are released and the device becomes ready. Otherwise the new object is stuck. With an IOMMU,
step 5 makes the memory free, and only the device stays out of use.

## Trust without an IOMMU

The checks in this record catch mistakes. They do not stop a driver that means harm, and they do not
stop a bad address in a correct driver. Without an IOMMU, a driver whose device can do DMA can:

- read and change all memory, including the kernel and other programs, and so do anything,
- raise any interrupt vector on any CPU, because an interrupt message is a memory write. A vector
  that was never bound stops the kernel with a panic, and a used one runs its handler.
- reach the registers of other devices,
- hang the machine.

With or without an IOMMU, a driver can also change the firmware or the flash of its device, if the
device has such a function. That change survives the reset and the next boot. And on some platforms
a malformed message [passes interrupt remapping](https://xenbits.xen.org/xsa/advisory-59.html) and
arrives as an NMI, which stops the kernel.

**The confirmation is the word of the device.** It protects against a fault and not against a device
that lies.

A process boundary around such a driver contains its ordinary bugs and lets the system restart it.
It is no protection against the driver.

| Where | What it shows |
| --- | --- |
| Boot log | `devices: no IOMMU in use, drivers are trusted with all memory` |
| Kernel log, at each assignment | The device and the word `trusted` |
| `DeviceInfo` | Flag 1 is clear. It needs translation **and** interrupt remapping, because translation alone does not stop a forged vector. |

`device_start` turns bus mastering on, so all of this holds from that call to the end of the use.
**The pins keep a request that is under way inside the memory of its driver.** It can write there until
the reset, and nobody else gets these frames before the fence. That holds for every address that the
driver has from `device_pin`. It does not hold for one that a driver made up or changed. The device then
reads or writes that memory, whoever owns it.

The strict profile will refuse `device_assign` with `Unsupported` if this flag is clear.

## The first driver

Built, for the test case `udev-driver` alone. The program `disk-driver` drives a VirtIO disk and
serves one client through a channel. The program `disk-client` tests and measures it. The kernel
claims the data disk at boot, as before, and two more disks are free. The kernel does not reset the
devices it owns.

**Boot files.** The programs come from the boot archive in memory, and `/disk` stays with the
kernel's driver. So no driver process is needed to find a driver. Moving that disk is other work,
and it must keep its driver in the archive.

The kernel's drivers and the program use the same libraries:

| Existing part | Change |
| --- | --- |
| `virtio-core` | The registers for MSI-X vectors at offsets 16 and 26. A driver [reads each one back](https://docs.oasis-open.org/virtio/virtio/v1.3/virtio-v1.3.html), because the device can refuse. |
| `virtio-blk` | The wait inside a request is the trait `Wait`. It names the vector of the queue, begins once for each request, and returns `Expired` or `Gone`. The kernel polls, and the program calls `interrupt_wait`. After `Gone` the library touches no register. |
| `pci` | Reading configuration space is the trait `ConfigRead` of its own, because a program cannot write it. The walk through VirtIO capabilities is here and no longer in the kernel. |

The disk sits behind a PCI Express port in the test machine, because QEMU's disk has a
function-level reset only there. The channel protocol belongs to the test and is not published: one
request at a time, up to 32 KiB in shared memory.

### Authority

| Time | Handles of the driver |
| --- | --- |
| Start | The device with `READ` and `WRITE`, and one end of an old channel with `WRITE` |
| Ready | The device, the reader of its connect channel, and the interrupt |
| Serving | The device, the interrupt, and the channel of its client |

It has no console, no directory, no devices root, and no right to stop or pass on its device. Its
exit status says why it ended. Memory objects stay mapped or pinned without a handle.

A `spawn` grant cannot carry the reader of a new channel ([ADR
0046](0046-handles-and-messages.md#old-and-new-operations-until-the-break)). So the driver makes the
connect channel itself, and sends the end to connect to whoever has started it. That message also says that
the disk works. A client connects with a HELLO, as to a boot service. The runtime checks the channel
capacity before accepting. The channel must carry a reply of 16 bytes and the one handle sent with
`Open`. The driver serves the first client that meets these conditions.

### What it does not trust

| From | Check |
| --- | --- |
| Client, messages | The driver has room for the largest message with the most handles. It closes every handle that comes with a request, and refuses a wrong length, an unknown kind, an unused field that is not 0, a range that the disk does not have, and more than 64 sectors. A message without an identifier gets no reply. |
| Client, memory | The driver makes the shared memory, so its size and its pages cannot change. A write takes one copy of the data into memory of the driver, and the disk gets that copy. |
| Client, behavior | A reply that finds the queue of the client full ends the driver. A write queued before the client closes can still run. The driver ends when it sees the closure on a receive or a reply. |
| Disk | The checks of `virtio-core` and `virtio-blk`: the index, the identifier, the length, and the status of each completion, and the place of each structure in its BAR. A request that the disk does not finish has a time limit. |

After a wrong completion, a passed time limit, or the end of the device, the driver replies that the
request is lost and ends. The kernel resets the disk, and another driver can have it. A driver that is
killed cannot reply. Its client then gets `OutcomeUnknown` from `channel_call`. A successful flush
makes completed writes durable. It cannot establish which sectors an earlier write with an unknown
outcome changed. The client can read the sectors back or reconcile them with its own records.

**Two copies.** The data goes between the pinned pages and a buffer of the driver, and between that and
the shared memory. The client could change a page while the disk reads it, and the pinned pages stay
with the device until its reset, longer than a client lives. The library owns its pinned pages alone.
The buffer shared with the client uses relaxed atomic accesses, so a copy can mix words from
different writes.

**The registers end with the device.** An access after `device_stop` is a page fault that ends the
driver. The driver asks for the interrupt with a deadline of 0 before each request, which fails if the device
is gone. A stop between that and the last register access of the request still ends the driver by a fault, and its
client gets `OutcomeUnknown`. Once `virtio-blk` learns that the device is gone, reinitializing
returns `Gone` without touching registers, and a later write leaves its pinned buffers alone.

The common and device configuration structures use 32-bit accesses. The notification structure
uses 16-bit accesses because the driver does not negotiate `VIRTIO_F_NOTIFICATION_DATA`.
[VirtIO 1.3 sections 4.1.4.3.1, 4.1.4.4.1, and 4.1.4.6.1](https://docs.oasis-open.org/virtio/virtio/v1.3/virtio-v1.3.html)
specify 4-byte alignment for common and device offsets and 2-byte alignment for the notification
offset in the 16-bit case. The transport checks the effective queue notification offset before
programming the queue.

### Waits

ABI 1.19 lets a wait set watch a device and its interrupts. This driver uses the calls in the middle
column.

| Wait | Call in this driver | Option with a wait set |
| --- | --- | --- |
| For a client or a request | `object_wait` for the channel, then `channel_receive` | Watch the channel and the interrupt in one set. A delivery count of 0 reports the end of the device's use. |
| For the disk | `interrupt_wait` with a deadline | Watch the interrupt, channel, and deadline in one set. Use `interrupt_wait` with deadline 0 to acknowledge a delivery. |
| For the first reset | `device_wait` | Watch the settled condition of the device. |

After an interrupt wakes the driver and the used ring is still empty, the driver checks the
monotonic deadline before it waits again. A new delivery can otherwise keep giving it a successful
wake after the deadline.

### Measurement

The release case runs 1,000 reads of each size from the same disk. The kernel driver runs
first. The client then times a request through the userspace driver through receipt of its reply,
leaving the returned bytes in shared memory. A read with one blocking wait uses one
`channel_call` in the client. The driver uses `object_wait`, `channel_receive`,
`interrupt_wait` with a zero deadline, `clock_read` for the request deadline, a blocking
`interrupt_wait`, and `channel_send`. A completion already in the ring can skip the blocking wait.
Interrupts without a completion can add calls.

The case reports call, switch, and interrupt totals for each client job. A job starts before the
manager sends it and ends after it receives the client's timing report. The totals cover job
receipt, reporting, and any intervening scheduling. The file job also opens the file in this window.
The sample times for each file read exclude that open. The kernel read jobs record elapsed time.

A refused request, a tight loop copying 32 KiB into shared memory without a context switch, and a
read from a file under `/disk` are separate measurements. They have different work and timing
windows from the disk read through the driver. The results describe QEMU software emulation on
an arm64 Mac. This release run on QEMU 11.1.2 measured the following sample times in microseconds.

| Job | Least | Median | Most |
| --- | --- | --- | --- |
| 512 bytes in the kernel | 13.9 | 18.9 | 97.9 |
| 32 KiB in the kernel | 75.9 | 81.9 | 275.9 |
| 512 bytes through the driver | 193.9 | 207.9 | 1609.5 |
| 32 KiB through the driver | 301.9 | 317.9 | 641.8 |
| Refused request | 123.9 | 124.9 | 1011.7 |
| 32 KiB shared-memory copy | 15.9 | 15.9 | 98.9 |
| 512-byte file read in `/disk` | 40.9 | 47.9 | 1082.7 |
| 32 KiB file read in `/disk` | 1557.5 | 3892.9 | 16972.6 |

The medians through the driver were 11.0 times the kernel median for 512 bytes and
3.9 times for 32 KiB in this run.

| Client job | Calls, client + driver | Switches, client + driver | Interrupts |
| --- | --- | --- | --- |
| 512 bytes through the driver | 1002 + 6000 | 1002 + 2000 | 1000 |
| 32 KiB through the driver | 1002 + 6000 | 1001 + 2000 | 1000 |
| Refused request | 1002 + 3000 | 1002 + 1000 | 0 |
| 32 KiB shared-memory copy | 2 + 0 | 2 + 0 | 0 |
| 512-byte file read in `/disk` | 2003 + 0 | 1 + 0 | 0 |
| 32 KiB file read in `/disk` | 33003 + 0 | 1 + 0 | 0 |

## Calls and records

The calls get provisional numbers from 85 in this order, in the next minor version after 1.7. A
deadline is a time of the monotonic clock in nanoseconds ([ADR
0061](0061-atomic-waits-wait-sets-timers-and-clocks.md#calls-and-units)): with 0 the call asks once,
and `u64::MAX` never passes.

| Call | Arguments | Right | Result |
| --- | --- | --- | --- |
| `device_info` | root or device, index `u32`, pointer to `DeviceInfo` | `READ` | 0 |
| `device_assign` | root, device number `u64` | `ADMIN` | Device handle with all its rights |
| `device_start` | device | `WRITE` | 0 |
| `device_stop` | device | `ADMIN` | 0. The device will end. |
| `device_wait` | device, deadline | `READ` | The state, once it is not preparing or stopping |
| `device_config_read` | device, function `u32`, offset `u32`, width `u32` | `READ` | The value |
| `device_memory` | device, BAR `u32`, offset `u64`, length `u64`, rights `u32` | `WRITE` | Memory handle |
| `device_ports` | device, BAR `u32` | `WRITE` | The first port |
| `device_pin` | device, pointer to `PinRequest` | `WRITE` | 0 |
| `interrupt_create` | device or mediated ports, index `u32` | `WRITE`; `READ` for ports | Interrupt handle |
| `interrupt_wait` | interrupt, seen `u64`, deadline | `READ` | The count |
| `port_read` | mediated ports, row `u32` | `READ` | The value of the row |

A BAR is `function << 8 | number`, and an interrupt index is `function << 16 | table entry`. For
serial input the index is 0.

A **device number** is `segment << 16 | bus << 8 | device << 3 | function`. This is also the number
of a device in the audit records of [ADR 0053](0053-event-log-and-audit.md). For a group it is the
lowest number in it.

`DeviceInfo`, 144 bytes, describes one function. On the root, the index counts all functions that
the kernel found. On a device it is the function index. A field that the function's header does not
have is 0.

| Offset | Field | Size | Meaning |
| --- | --- | --- | --- |
| 0 | number | `u64` | Device number of this function |
| 8, 10 | vendor, device | 2 `u16` | |
| 12 | class | `u32` | Class, subclass, interface, and revision, as in the register |
| 16, 18 | subsystem vendor, subsystem | 2 `u16` | |
| 20 | functions | `u32` | Functions in the group |
| 24 | state | `u32` | [State](#objects-and-rights). On the root that of the group, on a device that of this object, never of a later one. |
| 28 | flags | `u32` | 1 isolated by an IOMMU, 2 coherent |
| 32 | pinned | `u64` | Bytes pinned, for the group or for this object in the same way |
| 40 | reserved | `u64` | 0 |
| 48 + 16 *i* | BAR *i* length, for *i* from 0 to 5 | `u64` | 0 if there is none, or if the boot could not measure it |
| 56 + 16 *i* | BAR *i* flags | `u32` | 1 memory, 2 I/O, 4 prefetchable |
| 60 + 16 *i* | reserved | `u32` | 0 |

The kernel measures the lengths at boot, because that needs writes to configuration space.

`PinRequest`, 40 bytes:

| Offset | Field | Size | Accepted values |
| --- | --- | --- | --- |
| 0 | memory | `Handle` | A memory object |
| 8 | offset | `u64` | A multiple of 4,096 |
| 16 | length | `u64` | A multiple of 4,096, from 1 to 512 pages, and no overflow with the offset |
| 24 | addresses | `u64` | Pointer to one `u64` for each page |
| 32 | access | `u32` | 1 the device reads, 2 it writes, or both |
| 36 | flags | `u32` | 0 |

### Failures

The rows follow the [stages of a call](0045-memory-objects-and-user-copy.md#the-stages-of-a-call).
The first row that applies wins. These are the rows of every call, in order:

| | Case | Result |
| --- | --- | --- |
| 1 | A handle argument is stale, of another kind, or lacks the right. | `InvalidHandle`, `WrongKind`, `AccessDenied` |
| 2 | A number among the arguments is not accepted, see below. | `InvalidArgument` |
| 3 | A record to read is outside the range, not mapped, or not readable. | `InvalidArgument` |
| 4 | A page of that record cannot be supplied. | `PageUnavailable` |
| 5 | A value in the record is not accepted. | `InvalidArgument` |
| 6 | An output is outside the range, not mapped, or not writable. | `InvalidArgument` |
| 7 | The handle in the record is stale, of another kind, or lacks the right. | `InvalidHandle`, `WrongKind`, `AccessDenied` |
| 8 | A row of the call's own table | As it says |
| 9 | No room, see below | `OutOfMemory` |
| 10 | A page of an output cannot be supplied. | `PageUnavailable` |
| 11 | The device does not take the values that `device_start` or `interrupt_create` writes. | `Unavailable`. The kernel undoes them. |

Row 2 includes a `u32` argument that does not fit 32 bits. A failure has no effect that a program
sees, with one exception: `interrupt_wait` that ends with `TimedOut` has acknowledged `seen`.

| Call | Numbers not accepted, row 2 | No room, row 9 |
| --- | --- | --- |
| `device_config_read` | Width other than 1, 2, or 4. An offset that is not aligned to it, or at or above 256. | |
| `device_memory` | Offset or length not a multiple of 4,096. Length 0, or an overflow. No right, or another than `READ` and `WRITE`. | Object, handle slot |
| `device_ports` | | 8 ranges in the process |
| `device_pin` | | A limit of the device |
| `device_assign` | | Object, handle slot, the kernel's mapping of the MSI-X table |
| `interrupt_create` | | 8 interrupts of the device, vector, object, handle slot |

The first assignment of a device maps its MSI-X table for good, because `device_start` needs the
table and has no row for a lack of room. The mapping comes before the object and its handle. So a first
`device_assign` that finds no room for these can leave the mapping, once for each function. No program
sees it, and the next assignment takes it.

Row 8, for the calls that use a device (`device_config_read`, `device_memory`, `device_ports`,
`device_pin`, and `interrupt_create` on a device), begins with these two:

| Use of a device | Result |
| --- | --- |
| The state is not running. | `NotFound` |
| The caller is not the driver. | `AccessDenied` |

| Call | Case, in order | Result |
| --- | --- | --- |
| `device_info` | No function with this index | `NotFound` |
| `device_assign` | No function with this number | `NotFound` |
| | The state is kernel, preparing, ready, running, or stopping. | `Busy` |
| | The function cannot be given out, see [Groups](#groups). That includes a memory BAR without a range of its own, and an MSI-X table that overlaps RAM or the framebuffer. | `Unsupported` |
| `device_start` | Preparing | `Busy` |
| | Running | `AlreadyExists` |
| | Stopping, ended, or stuck | `NotFound` |
| `device_stop` | Stopping, ended, or stuck | 0, and nothing changes |
| `device_wait` | Not preparing or stopping | The state, also if the deadline has passed |
| | The deadline has passed. | `TimedOut` |
| `device_config_read` | No such function in the group | `NotFound` |
| `device_memory` | No memory BAR with this number | `NotFound` |
| | The BAR has no address, does not start on a page, or lies above the physical addresses of the CPU, or a firmware table cannot be read. | `Unsupported` |
| | The range leaves the last page of the BAR. | `InvalidArgument` |
| | A page of the [table](#registers) | As it says |
| `device_ports` | No I/O BAR with this number | `NotFound` |
| | The BAR cannot be opened, see [Direct](#direct). | `Unsupported` |
| | It is open already. | `AlreadyExists` |
| `device_pin` | Not anonymous memory, or a guard that ADR 0049 refuses | `Unsupported` |
| | The range leaves the object. | `InvalidArgument` |
| `interrupt_create` | No table entry or set with this index | `NotFound` |
| | The entry or the serial input has an interrupt object. | `AlreadyExists` |
| `interrupt_wait` | The device is not running any more. | `NotFound` |
| | `seen` is above the count. | `InvalidArgument` |
| | Another thread waits, or the deadline is not 0 and the interrupt has an entry in a wait set. | `Busy` |
| | The count is above `seen`. | The count, also if the deadline has passed |
| | The deadline has passed. | `TimedOut` |
| `port_read` | The caller does not own the interrupt object of the set. | `AccessDenied` |
| | No such row | `NotFound` |
| `address_space_map` of a register range, after the check of the object handle | Another address space than the driver's | `AccessDenied` |
| The same, and `address_space_protect` of one before the check of its pages | The device is not running. | `NotFound` |

A register range or an interrupt in a message or in `duplicate` returns `AccessDenied`. A register
range as a buffer of any call is `InvalidArgument`. Later work adds `QuotaExceeded`, `Revoked`, and,
for `device_assign`, `AuditUnavailable`.

## The architecture interface

These join the contract of [ADR 0047](0047-kernel-architecture-interface.md).

- A user mapping can be uncached device memory.
- A message interrupt can be given back. The backend answers whether its vector is still pending or
  in service.
- The backend keeps the count, the acknowledgment, and the mask of each source, because its handler
  changes them. The kernel gives it the register of the mask word and both of its values.
- An opaque set of port ranges belongs to a process. The switch loads it, and two operations open
  and close a range on the running CPU. An architecture without ports has an empty type, and opening
  one is `Unsupported`.
- One operation performs a row of the mediated table.
- The backend reports the memory of the interrupt controllers and of configuration space, and the
  port blocks of the firmware.
- Configuration access keeps its backend for each architecture. The exception for the concrete
  `PciConfig` in ADR 0047 ends, because the registry uses a neutral interface.

ARM64 has no user mode yet, so nothing of this runs there. Until then its backend returns
`Unsupported`, and the image has to build. Later it needs messages through its interrupt controller,
device memory attributes, and a coherence flag that can be clear. It has no direct ports. Its serial
port can fill the same row, because the row names no register.

## Alternatives

| Alternative | Why not |
| --- | --- |
| Map any physical address for a privileged driver, and open all ports, as [Redox](https://gitlab.redox-os.org/redox-os/base/-/raw/main/drivers/README.md) does with `iopl` and its memory scheme | A wrong number in one driver then reaches every device, also with an IOMMU. |
| A pin with a handle and an [unpin call](https://fuchsia.dev/reference/syscalls/pmt_unpin), and a call that [releases a quarantine](https://fuchsia.dev/reference/syscalls/bti_release_quarantine), as in Zircon | Without an IOMMU the kernel would trust the driver about when memory is free. |
| All ports through calls, as in the [seL4 manual](https://sel4.systems/Info/Docs/seL4-manual-latest.pdf), 8.2.2 | A device's own ports would pay a system call for each access and gain no safety. |
| Mask at every delivery | Two more register accesses for each interrupt. The storm bound improves by one. |
| Turn bus mastering off and skip the reset | The device keeps its queues and addresses, and the next driver turns bus mastering on again. |

## Consequences

- A device without MSI-X, or without a function-level reset, has no user-space driver yet. In QEMU
  that includes AHCI, USB, and network cards of the e1000e type. A device number with several
  functions has none either.
- **ADR 0055 changes in four places.** A vector can come back. A stray message on a used vector is
  counted. The handler masks an entry, at the second delivery. MSI-X is turned on once with every
  entry masked, and each interrupt then sets up its own entry without quieting the device.
- ADR 0048 says that a device interrupt sets a bit in its object. It raises a count outside the
  object instead.
- These [invariants](../invariants.md) change:

| Invariant | Change |
| --- | --- |
| A6 | `OBJECTS`, then `PCI`, then `MEMORY`. Nothing under `PCI` takes `OBJECTS`. |
| C1, C2 | The owner of serial input, and the emptying when it comes back |
| D1, U1, G6 | Register mappings in user space, and their cache mode |
| D2, F2, G1, O1 | A pin is one more owner of memory, and an identity is not one. |
| D4, I1, I3 | The handler writes a mask word, and calls share its state with interrupts masked. |
| H4, S6 | The new kinds, and the count as a third condition |
| I4, O7 | Waiting devices are no work, and the kernel thread runs the teardown. |
| I6 | Vectors in reuse |
| U4 | The bitmap and the limit of the TSS |

New ones say that each device has one owner, and that no pinned frame is reused before a confirmed
reset and the fence.

## Order of work

Every case passes after each step, and each step is right without the later ones.

| Step | Content | Needs | Files |
| --- | --- | --- | --- |
| 1 | The registry: owners, the cut scan, saved settings, BAR lengths, bridge BARs and ROMs, one mapping of each MSI-X table, memory ranges and port blocks of the firmware tables, the boot log lines. The pure parts, which are the steps of the reset and the checks of pages, ports, and groups, go into the `pci` crate, where they have host tests. The kernel only drives them. The kernel claims its disk and network card and does not reset them. The test machine gets disks behind root ports. No call. | | `system/device-manager/pci/`, `kernel/acpi-tables/`, new `kernel/src/devices/registry.rs` and `reset.rs`, `devices/mod.rs`, `block.rs`, `net.rs`, `virtio.rs`, `message_interrupts.rs`, `arch/mod.rs`, `arch/x86_64/interrupts.rs`, `interrupts/firmware.rs`, `arch/aarch64/mod.rs`, `tools/check-layout.sh`, `tools/test-serial.sh` |
| 2a | Root and device objects, `device_info`, `device_assign`, `device_wait`, the first reset on the kernel thread, the stuck state and its second try, the last handle | 1 | `protocols/kernel-abi/`, `runtime/native/`, new `objects/device.rs`, `objects/mod.rs`, `reaper.rs`, `wait.rs`, new `syscall/device.rs`, `syscall/mod.rs`, `process/`, `scheduler/`, `devices/`, `system/device-manager/pci/`, `tests/` |
| 2b | `device_start`, `device_stop`, `device_config_read`, the teardown, bus mastering off at a restart. Decoding and bus mastering stay off. | 2a | `protocols/kernel-abi/`, `runtime/native/`, `devices/registry.rs`, `reset.rs`, `objects/device.rs`, `reaper.rs`, `syscall/device.rs`, `console/shell.rs`, `arch/x86_64/mod.rs`, `system/device-manager/pci/`, new `tests/kernel/devicetest/` |
| 3 | `device_memory`, uncached user mappings, their withdrawal. Decoding comes on. | 2b | `memory/`, `kernel/mapping-table/`, `objects/mod.rs`, `address_space.rs`, `arch/x86_64/paging.rs`, `syscall/memory.rs`, `user_memory.rs`, `device.rs` |
| 4 | Interrupt objects, the mask, vectors in reuse. MSI-X and bus mastering come on. | 3 | `arch/x86_64/message_interrupts.rs`, `interrupts.rs`, `local_apic.rs`, `devices/message_interrupts.rs`, `objects/device.rs`, `wait.rs`, `scheduler/mod.rs`, `syscall/device.rs`, `system/device-manager/pci/` |
| 5 | `device_pin`, release in the teardown | 2b | `objects/device.rs`, `memory/`, `syscall/device.rs` |
| 6 | The bitmap and `device_ports`. The serial input and `port_read`. | 2b; 4 for the serial input | `arch/x86_64/gdt.rs`, `serial.rs`, `interrupts.rs`, `arch/mod.rs`, `scheduler/mod.rs`, `objects/`, `console/mod.rs`, `syscall/device.rs` |
| 7 | The driver, its client, and the measurement | 3, 4, 5 | `drivers/virtio/core/`, `drivers/storage/virtio-blk/`, `system/device-manager/pci/`, `devices/virtio.rs`, new programs in `tests/kernel/`, `Cargo.toml`, `tools/build-image.sh`, `tools/test-serial.sh` |

Paths without a leading folder are in `kernel/src/`. Each step updates the invariants it changes and
brings its tests.

## Open decisions

| Decision | Owner | Deadline |
| --- | --- | --- |
| `port_write(ports, row, value)`. The row defines the values that the kernel accepts. The clock row writes the index and the data in one step and keeps the bit that masks the NMI as it is. The keyboard row refuses the commands that reset the machine or write the output port. | Clock service, input service | The form before the freeze, the rows with those services |
| Unpin with a number for each pin, the group of a function in `DeviceInfo`, groups of several functions, low addresses | IOMMU work | Before the freeze |
| Reset and interrupts for devices without MSI-X or a function-level reset | The first such driver | With that driver |
| Whether a device interrupt takes the CPU from a busy program | Work on several CPUs | With that work |

## Tests and evidence

Each case runs in debug and in release on QEMU's software emulation. The hooks exist only in test
kernels. The disk is `virtio-blk-pci` behind `pcie-root-port`. `udev-reset`, `udev-stop`,
`udev-restart`, `udev-blk`, `udev-driver`, `udev-set`, and `udev-negative` have two of them, each
behind its own root port. The second one uses `disable-legacy=off` and has an I/O BAR. The negative
case adds another transitional disk so it can open two I/O BARs while preserving the modern
disk for the MSI-X tests. The serial phase runs in that same negative boot.

Every row of `udev-blk` and `udev-driver` is built. In `udev-blk` the test kernel starts most of the
reads with the kernel's own code for the disk. One program, `devicetest`, reads a sector by itself. It
gets every address that it gives to the disk from `device_pin`. `udev-driver` has the driver and its
client.

The test can make the driver publish a request without notifying the disk. The kernel checks
that the driver is parked for the disk interrupt and that the client is still waiting. It can
then notify the disk with the queue interrupt muted, end the driver, stop the device, or supply
interrupts without a completion.

| Case | Check | Change that must fail it | What QEMU cannot show |
| --- | --- | --- | --- |
| `device-reset` | The kernel's disk cannot be claimed twice or reset. Two disks that nobody owns are reset. Each reset is confirmed, and the settings are back. The first disk has forgotten its queue, and it works again with its content. Nobody can claim or reset a function during its reset. With a hidden confirmation the reset has failed, and a second one succeeds. The MSI-X table is mapped once, and in one page with its pending bits. | No owner check, a reset without an owner, a BAR not restored, a time limit taken for a confirmation, or a table mapped at each use | A device that fails, or that shares a page with another one. The host tests cover them. |
| `udev-driver` | The client pipelines operations on `/disk` with requests to the driver. It copies a file to the disk and writes the bytes read back into a new file. Afterward the host finds the same content in both files and on the disk. | A pin that gives a wrong address, a sector that is off by one, or a copy that ends too early | |
| `udev-driver` | A client sends invalid hellos and requests with up to 8 KiB and 8 handles, including a HELLO on a channel that cannot carry the handle for `Open`. It changes the shared memory during a write, reads no reply, or goes away. The driver refuses, goes on, or ends with a reason, and no other sector changes. | A handle that stays, a missing check, or a wait for the client | Two programs that run at the same time |
| `udev-driver` | The driver is killed while its client waits. The client learns it. The next driver finds everything that a flush had confirmed. | A write that is confirmed and not done | A disk with a cache that loses power |
| `udev-driver` | The disk reports an unknown request, a length that is too large, and an index that is too far, which the test kernel writes into the ring. A read on the second disk succeeds. The next is published and never completes, even as the test sends interrupts before and after the deadline. The device is stopped while it is idle and during a request. Each time the client learns that the request is lost, and the driver ends with its own reason. | No check of a completion, no deadline, or no question before a register | A disk that does this by itself |
| `udev-blk` | The disk is slowed, and the driver is killed with a read under way. No handle or mapping of the memory is left, and its frames stay out of use until the fence. Then the kernel fills them with a pattern at once. After 4 seconds the pattern is unchanged. | Frames free before the fence | That the reset and the fence are needed. Bus mastering off is enough there. |
| `udev-blk` | The kernel records each step of the teardown. The release asserts that steps 1 to 5 of the same teardown came before it, once each and in order, with a confirmed reset. | Any step left out or moved | |
| `udev-driver` | A new driver gets the disk and works. 50 rounds, with two drivers at a time, leave every count as it was, the pages of the kernel's window for device memory included. `udev-blk` has 12 more. | BARs not restored, a table mapped again, a vector or a reference lost | |
| `udev-blk` | A hook raises the interrupt after the check of the count, when the thread is registered and has not parked yet. The wait returns at once. | A park that does not look at the count | |
| `udev-blk` | The driver completes 100 reads by looking at the queue and never waits. The count stops at 2. Other programs go on. One wait with the count delivers again. | No mask in the handler | Messages on their way when the mask is written |
| `udev-blk` | A hook raises two deliveries between the flag and the mask word of an unmask. Afterward the flag equals the mask bit in the table, and a source that is never acknowledged stops again. | Interrupts on in that step, in either order of the two writes | |
| `udev-blk` | Waits with an older `seen`, and with a deadline of 0. The first leaves the mask. The second returns `TimedOut` and unmasks. | Unmask for every `seen` | |
| `udev-blk` | A masked entry is closed and opened again 200 times. Each time it delivers and stops at 2. An old handle is closed after a new driver has opened the same entry, which still delivers. A hook sends a stray message to a free vector. | A new vector each time, an old acknowledgment or flag, a mask of the new owner's entry, or a panic | A message that is late by itself |
| `udev-reset` | A hook hides the confirmation and clears the BARs. The device is stuck with its frames, `close` of the driver returns, and all handles go. After the hook ends, `device_assign` frees the frames and gives a working device. | A time limit taken for a confirmation, pins that only a handle can reach, or checks that read the device again | A device that fails |
| `udev-reset` | A handle to the stuck object is kept. It reads stuck with its bytes, and ended with 0 from the second try on, also while a new driver runs. | The state or the bytes of the group on a device handle | |
| `udev-reset` | A driver ends, and its device gets stuck with pinned pages. A second try takes them over and gets stuck too, and then every handle goes. The kernel finds none of the frames free after either. The third try, with a confirmed reset, frees them all, one in each turn, before the device is ready. | Pins released after a failed reset, forgotten by a new assignment, or left in a device that is ready | A device that writes meanwhile |
| `udev-reset` | The last handle goes while preparing, ready, stuck, and ended, and with a dropped message. Each release returns before a reset ends, the trace shows one reset at a time, and the count of objects is as before. | A second reset, a teardown inside the release, or an object that stays | |
| `udev-reset` | A hook keeps transactions pending until the test ends it. Meanwhile 20 processes start and end. With no program running, the kernel counts a halt in each tick. | A kernel thread that waits inside a step, or a device that counts as work | |
| `udev-stop` | Bus mastering is on in a running device. `device_stop` by the driver and by another process, the last handle, and each end of the driver find bus mastering off when they return, with no step of a reset done. | Bus mastering left on, or a teardown that waits for a tick first | DMA under way. `udev-blk` has it. |
| `udev-stop` | The kernel records the close, the end of the withdrawal, the start of the reset, the restored BARs, the fence, and the release. Each teardown has all six once and in this order. | Any step left out or moved | Step 6 with vectors. `udev-blk` has it. |
| `udev-stop` | A device has 32 pins of memory without a handle or a mapping, and one interrupt. After a stop, the last handle, and the end of the driver, the kernel takes every free frame before the reset is over, and none of these is among them. They are free after the fence. The kernel thread releases one pin in each turn. The device stays in its state until the last one is gone, and only then its vector comes back. | Pins released before the reset or forgotten at the end of the driver, all of them in one turn, or a device or a vector that is free before the pins are gone | A device that writes then |
| `udev-stop` | `device_stop` while preparing, before the reset starts and after it, and while ready, stopping, stuck, and ended. The driver ends before, in, and after its `device_start`. The process has settled while its device is still stopping, and another process waits for the device. | A second reset inside the first, a device that keeps a driver that is gone, or an end that waits for the device | |
| `udev-stop` | The reaper takes one step at a time at the end of a driver with two devices, and another process looks at its channel after each step. The first device stops, then the second one, and then the channel is closed. | Both devices in one step, or a stop after the loss of the channel | |
| `udev-stop` | The kernel does what it does before a restart, once while the first reset has not begun and once in its silence. Bus mastering is on both times. It goes off the first time, and nothing touches the device the second time. | Every preparing device left alone, or none | A device that is hurt by an access in its silence. The host tests report one. |
| `udev-stop` | A hidden confirmation in the teardown leaves the device stuck, without a fence and without a release. A new assignment gives a working device. | A stuck device that is free | A device that fails |
| `udev-stop` | An ordinary program uses every call through the runtime, writes and reads a register of the disk, and ends as the driver of a device with its registers mapped. | A wrapper with a wrong number or argument | |
| `udev-restart` | The machine restarts while one device runs and another one is stuck, both with bus mastering on. A hook reads the command registers directly before the reset of the machine. Both are off, and the kernel's own disk is as before. | The step left out, only for running devices, or for every device | A device that writes during the restart |
| `udev-negative` | Each failure row, pairs where the first wins, and each limit. A hook makes the device refuse a value of `device_start` and of `interrupt_create`. | A row or a limit left out, or rows in another order | A BAR without an address, and a firmware table that cannot be read. The host tests cover them. |
| `udev-negative` | A pin of a part of an object gives the addresses of its frames in order, also for pages that no program has touched and for a second pin of the same pages. It outlives a protect, an unmap, and a close. While `device_pin` waits for a page, the device stops, the handle of the memory or of the device closes, or the addresses are unmapped. The next round reports that, and nothing is pinned. An object with two pins stays with its program after the end of the device, in the same pages, until the program closes it. | Another page, an effect before the last check, a handle that only the first round looks up, a pin without a reference, or one that drops two | |
| `udev-negative` | A table that a hook puts in RAM is `Unsupported`, and one that a hook makes too long for the kernel's window has no room. Without a free object, the first assignment leaves the mapping once, and the next one takes it. After a refused `interrupt_create` the kernel takes the same vector next. | One result for both, a table mapped at each try, or a refused vector that counts as used | |
| `udev-negative` | The page of BAR 1 with the MSI-X table is refused, and so is the page after the last one of BAR 4. | No check in the call | The other pages. This table and its pending bits share one, and the firmware gives each BAR its own. The host tests cover them. |
| `udev-negative` | The test kernel reads the page table entries of a register range, after a map and after a protect from no access: uncached and not executable. It does the same for a part of a BAR, of an object, and of a mapping, and for a map in groups of one page. A register range as a buffer and as a word is refused, and so is its handle in a message. | A mapping with the normal mode, also after a protect, one that shows another page, or a buffer in device memory | The effect of a cached mapping |
| `udev-negative` | A driver reads its own port directly after `device_ports`. In a run each, a port of the other disk, a word across the end of its range, 0xCF8, and 0x3F8 end the program. So does its port in a process without ports that runs next. | The bitmap changed only at a switch or left on for the next process, a range one port too long, or all ports open | A CPU that keeps the bitmap |
| `udev-negative` | Process A has opened its ports and stays. Process B opens ports of the other disk and, before any switch, reads a port of A, which ends it. In a second run B reads it after a switch from A, with its own ports open since before. | Ranges of another process left open at one of the two places | As above |
| `udev-negative` | The test kernel asserts the segment limit of the TSS and the closing byte. | Either one missing | A wrong access. No port of a test device lies at the end of the range. |
| `udev-negative` | A driver with both disks stops one. Without a switch, a port of the other one still works, and then a port of the stopped one ends the program. | Ports closed only at a switch, or all of them | As above |
| `udev-negative` | A second claim and a claim of the kernel's disk are `Busy`. A bridge and a function without a reset are `Unsupported`. Use by a process that is not the driver is refused. The test kernel calls the map with another address space, which no program can name yet. | No owner check, or `Unsupported` before `Busy` | |
| `udev-negative` | A hook makes each group of a change one page. `device_stop` runs while a sibling writes to a register, and in the middle of a map and of a protect of BAR 4. In a second run another sibling calls `exit` meanwhile. No entry is left, and step 3 comes after the change has ended. The test kernel counts the entries itself when the reset begins. | A withdrawal that does not wait for a change, or that takes an ended process for a stopped one | |
| `udev-negative` | The kernel thread takes one step at a time after `device_stop`, and one page goes in each. The stop also works with no free frame and no free range. The withdrawn range is reserved. | More than one group in a hold, a withdrawal that needs memory, or a range that is free afterward | A range of more than 512 pages |
| `udev-negative` | The first process passes a copy on, and the receiver takes 300 bytes that arrive at once. A second `interrupt_create`, and `port_read` by another process, are refused. The holder ends, and a second one gets the input. A hook sets a kept error bit before that, and the first value does not show it. | A handler that still takes bytes, no owner check, or old error bits | Lost bytes. QEMU holds the sender back. |
| `udev-negative` | The holder ends with an unread byte in the receiver, put there by the port's own loopback. The test kernel asserts, before interrupts are on again, that the receiver is empty and that the old console has the byte. | No emptying | The dead line. QEMU can raise it again by itself. |
| Host tests, `pci` crate | The reset against a made-up device and clock: one that ignores it, one with an ID that comes late, one that lost its BARs in a failed try, pending transactions that end late or never, and the tick on which the 100 ms end. The MSI-X table in a 32-bit BAR and in one above 4 GiB. | The command register as the only sign, a witness that is not written, the upper half of an address ignored, 11 ticks, or no wait for the pending bit | |
| `udev-negative` | The registers of two devices lie page by page in turn. A protect of all of them takes the lock of the registry once, and it is refused after the stop of one device. A hook takes all physical addresses from the CPU, and `device_memory` is `Unsupported` before it looks at the range. | A look at the first range only, a lock for each range, or no limit | A BAR above the addresses of a real CPU |
| Host tests, `pci` crate | Each row of the page table and each refused group, also for each kind of memory BAR and ROM without a range of its own, and the ports that stay off, with made-up functions, bridges, ROMs, and memory ranges, a cut scan, and a set multi-function bit. Pending bits on their own page. BARs of 256 bytes and without an address. A firmware table that cannot be read. Reserved ranges around a BAR and across it. Fixed decoding bits, odd addresses and sizes, and Enhanced Allocation. I/O BARs of 512 ports, at the end of the range, and on a port block of the firmware. | One of the checks left out | |
| Host tests, `kernel-abi` | Both record layouts | A field at another offset | |

**Checked for this record**, with QEMU 11.1.2 and without Axiom code: data under way lands during
the stop or the reset and not later, what the reset clears, the bitmap without a new `ltr`, a vector
raised by a DMA write, and the devices named here.

**Not checked**: everything in the kernel that is not built yet, and everything on hardware. That includes whether the
bitmap can change without a new `ltr`. The PCI specifications are not public, so these are second
hand: the function-level reset, its 100 ms, and what it clears; the pending transactions bit; the
limit of 256 ports; the root port that repeats a read; and the rule that a configuration read pushes
earlier writes ahead. That rule holds for one traffic class, the one that devices use without
further setup.

## Sources

Checked on 2026-12-30.

- Intel, *Software Developer's Manual*, version 093: [volume
  1](https://cdrdv2-public.intel.com/929351/253665-093-sdm-vol-1.pdf), 20.5.2 for the bitmap;
  [volume 3A](https://cdrdv2-public.intel.com/929359/253668-093-sdm-vol-3a.pdf), 13.11 for messages.
- OASIS, [*VirtIO* 1.3](https://docs.oasis-open.org/virtio/virtio/v1.3/virtio-v1.3.html): reset 2.4,
  buffers of a live queue 3.3.1, the window 4.1.4.9, vectors 4.1.5.1.2.
- Linux documentation: [VFIO](https://docs.kernel.org/driver-api/vfio.html) for groups and its mode
  without an IOMMU, [MSI](https://docs.kernel.org/PCI/msi-howto.html) and
  [PCI](https://docs.kernel.org/PCI/pci.html) for the order of writes.
- Xen, [advisory 59](https://xenbits.xen.org/xsa/advisory-59.html), for messages and interrupt
  remapping.

This record adds to ADRs [0037](0037-device-access-and-dma.md), 0044, 0045, 0047, 0049, 0053, 0059,
and 0063, and changes 0048 and 0055.
