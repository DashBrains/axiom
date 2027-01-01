# ADR 0055: x86-64 ACPI, APIC, and message interrupts

- Status: accepted
- Date: 2026-12-29

## Decision and scope

On x86-64, Axiom reads the interrupt layout from the firmware's ACPI tables, masks the legacy interrupt
controller (PIC) for good, and takes its tick from the local APIC timer. The I/O APIC delivers the serial
interrupt. The kernel can also receive message interrupts (MSI and MSI-X). This replaces the PIC and the
interval timer (PIT) that [ADR 0034](0034-architecture-boundary-and-kernel-execution.md) keeps "until
replaced". The tick stays 1/100 second. No system call, right, or error code changes.

It supports UEFI machines with an XSDT, a local APIC in xAPIC mode, and a usable route for COM1.
The MADT also supplies up to seven secondary CPUs, which the kernel starts and leaves idle
as described in [ADR 0062](0062-several-cpus.md).

| Later work | What it adds |
| --- | --- |
| User-space device access | Interrupt objects, message interrupts for drivers, reuse of vectors |
| Waits and clocks | Clock resolution, the unit of timeouts, see [ADR 0061](0061-atomic-waits-wait-sets-timers-and-clocks.md) |
| IOMMU record | DMAR table, interrupt remapping, x2APIC |
| ACPI power work | Power off, sleep, and the firmware's bytecode (AML) |

## Firmware memory

The x86-64 boot adapter splits today's `OtherReserved` by the UEFI type, which the boot loader keeps. [BOOT]

| Kind | UEFI types | Table copy | Device mapping |
| --- | --- | --- | --- |
| `Usable`, `KernelReserved` | As today | Refused | Refused, as today |
| `FirmwareRam` | Runtime services code and data (5, 6), ACPI reclaim (9), ACPI NVS (10) | Allowed | Refused |
| `DeviceMemory` | Memory-mapped I/O and ports (11, 12) | Refused | Allowed |
| `OtherReserved` | Reserved (0) and all others | Refused | Allowed |

UEFI puts ACPI tables in types 9 and 10. [UEFI] Type 0 is not proof of RAM. QEMU's firmware
uses it for the PCI configuration window, where a read reaches device registers.

**Copy.** `memory::copy_firmware(address, length)` returns a buffer from the heap, or an error if the heap
is full. It reads through the existing mapping of physical memory, which widens invariant P1 by one named
reader. It refuses address 0, any overflow, and a range that `FirmwareRam` regions do not cover without a gap
or that any other region overlaps. The parser sees only the copy.

**Cache types.** The loader's mapping of physical memory also covers device registers, with
write-back page attributes. Axiom does not change it. It relies on the firmware's memory type registers
(MTRRs) to make device ranges uncacheable under every mapping, as device mappings already do today. No test
on real hardware has checked this. `memory::mmio::map` therefore refuses `FirmwareRam` and the framebuffer.

## ACPI tables

The boot loader passes the root pointer (RSDP) from the UEFI configuration table. The kernel never
scans for it. `BootData` gets the field `acpi_root: Option<u64>`, which ARM64 can fill too.

| Table | Read | Rules |
| --- | --- | --- |
| RSDP | 20 bytes, then the declared length | Signature and first checksum, then revision 2 or later, declared length 36 to 4,096, and the second checksum over it. The XSDT address is not 0. |
| Every other table | 36-byte header, then the whole table | Signature, length up to 64 KiB, and checksum over the length of the copied table. The copied header must equal the first one. |
| XSDT | Entries as little-endian bytes, 4-byte aligned in QEMU | Length 36 plus a multiple of 8, at most 128 entries |
| MADT (`APIC`), at least 44 bytes | Type 0 (local APIC), 8 bytes. Type 1 (I/O APIC), 12 bytes. Type 2 (override), 10 bytes. Type 9 (local x2APIC), 16 bytes. | An entry has at least 2 bytes and ends inside the table. Each read type has exactly its length. Processor entries contribute enabled, distinct IDs below 255 in table order. At most 8 I/O APICs, with nonzero, page-aligned, distinct addresses and distinct bases. At most 16 overrides, with bus 0 and one for each source. Other types are skipped by length. |
| FADT (`FACP`), at least 116 bytes | Flags at 112, timer port at 76 and its length at 91, extended address at 208 | See "Reference clock". A field counts only if the length covers it. |
| MCFG, at least 44 bytes | Records of 16 bytes: base, segment, first and last bus | At most 16 records and no rest. First bus not above the last, no overlap in a segment, and `base + ((last + 1) << 20)` fits. Parsed and host-tested only. |

An XSDT entry whose header cannot be copied is skipped. Of several tables with one signature, the first
readable header counts. If its body is bad, the table is bad.

**The parser** is a new library, `kernel/acpi-tables/`: `no_std`, no `unsafe`, no allocation, no
dependency, with the lints for untrusted input. It takes byte slices and knows no architecture.

| Option | Licence and normal dependencies | Assessment |
| --- | --- | --- |
| Own parser | None | Chosen. Five layouts, a few hundred lines. |
| `acpi` 6.1.1, 2026-03-08 | MIT or Apache-2.0. `bit_field`, `bitflags`, `byteorder`, `log`, `pci_types`, `spinning_top`, `lock_api`, `scopeguard`. | Rejected |
| `acpi` 7.0.0-pre2, 2026-11-15 | Same licence. The same, `smallvec`, `static_assertions`. | Rejected. A pre-release. |

In a host test, the MADT iterator of both versions did not end on an entry of length 0 and returned a
2-byte entry as a full one. Both only warn about a wrong RSDP checksum. [CRATES] Axiom would have to check every
table first, which is most of the parser. The ACPI power work compares crates again.

## Controllers

**Local APIC.** CPUID must report it before the kernel reads `IA32_APIC_BASE`. That register alone gives the
address. The MADT's own address and its type 5 are not read. The globally enabled bit must be set, x2APIC
mode off, and the boot CPU's ID below 255. An APIC that is only disabled in its spurious vector register is
fine.

**xAPIC only.** Intel recommends a handoff in xAPIC mode when all IDs are below 255, and calls
interrupt remapping a prerequisite for x2APIC. [SDM 13.12] QEMU 8.2 cannot emulate x2APIC without KVM.
A machine that starts in x2APIC mode stops with an error. Register access stays in one file.

**Pages.** The page of each controller is aligned, distinct, and outside all RAM and the framebuffer. Each I/O
APIC reports its last pin in register 1. The value `0xFFFF_FFFF` and a last pin above 119 are refused, because
the 8-bit register index ends there. The interrupt ranges of two I/O APICs must not overlap or pass 32 bits.

| Vectors | Use |
| --- | --- |
| 0 to 31 | CPU exceptions |
| 32 to 47 | Where the PIC would deliver. Never assigned. |
| 48 | COM1 |
| 49 to 127, 129 to 239 | Message interrupts |
| 128 | The system call gate |
| 240, 241 | Local timer, local APIC error |
| 242 | Nudge between CPUs |
| 243 to 254 | Reserved. 254 fills masked entries. |
| 255 | Spurious |

## Takeover at boot

There are two interrupt tables. The takeover table has the exception gates and, for every vector from 32 to
255, a gate that only counts and acknowledges. The final table has the vectors above and the system call gate.
Both have an NMI gate that panics by name, so an NMI is fatal at any time after `arch::init`. No user
program runs before the final table is loaded.

`arch::start_interrupts` runs once on the boot CPU, with interrupts off and no lock held:

| Step | Action | Stops if |
| ---: | --- | --- |
| 1 | Read the tables. Check and map all controllers. | A rule above fails |
| 2 | Move the PIC to 32 to 47, then mask all 16 lines, whatever the MADT says. Read both masks back. | |
| 3 | Mask every I/O APIC pin with the low half `0x0001_00FE`. This also ends its PIC delivery (ExtINT). Wait until no pin has a delivery pending, at most 100,000 reads for each. | A delivery stays pending |
| 4 | Mask the local entries that the APIC's version register reports, also with vector 254. This turns ExtINT on LINT0 off. Write 0 to the timer's count. | |
| 5 | Task priority 0, spurious register `0x1FF`. Write the error register twice, then set the error entry to 241. | |
| 6 | Acknowledge until the in-service registers are 0, at most 256 times. | Not empty |
| 7 | Check the pending registers for vectors 16 to 31, which would look like exceptions. | One is set |
| 8 | Run `sti; nop; cli` once even if the pending registers are empty. A forwarded PIC interrupt can bypass them. While a vector is pending, repeat at most 256 more times. Check for vectors 16 to 31 before each round. The `nop` ends the one-instruction delay after `sti`. | A vector from 16 to 31 is pending |
| 9 | With interrupts off, read both register sets again. | Not empty |
| 10 | Load the final table. | |
| 11 | Measure the timer's rate. | No usable reference |
| 12 | Route COM1, start the timer, allow interrupts. | |

A takeover gate writes an EOI only if its own in-service bit is set, and 255 never does. All register
accesses are aligned and 32 bits wide. After step 12, an unexpected vector is a kernel panic that names it.
A message from a device that the firmware left active would end there too.

**COM1.** Line 4 uses the interrupt number, polarity, and trigger of its override. Without an override, or
where the flags say "as the bus", it is number 4, active high, edge. ACPI assumes that ISA lines without an
override map one to one. [ACPI 5.2.12.5] Bits 4 to 15 of the flags are ignored. The entry is written high half
first, then the low half still masked: fixed, physical, the boot CPU's ID, vector 48. Then the mask is cleared.

An I/O APIC neither delivers nor keeps an edge on a masked pin. [IOAPIC] So the kernel empties the receiver once
after the unmask, through `console::receive_interrupt`, with interrupts still off. No other pin is routed.
PCI's shared interrupt pins need AML.

**End of interrupt.** Each handler of a fixed interrupt writes the EOI register once, before any thread
switch. A spurious interrupt gets none, and neither do exceptions or system calls. [SDM 13.8.5, 13.9]

**Error handler, vector 241.** It writes and reads the error register, adds the bits to a counter word, and
writes the EOI.

## Timer and time

The timer runs in periodic mode, divided by 16 (register value `0b0011`), on vector 240. Its count is the
measured rate divided by 100, rounded to nearest.

### Reference clock

| Source | Assessment |
| --- | --- |
| ACPI power-management timer, 3,579,545 Hz | First choice. It counts up. Only its low 24 bits are used, which wrap after 4.7 s. |
| PIT channel 2, 1,193,182 Hz | Fallback. It counts down. |
| HPET | Rejected. One more table and driver, and no gain. |
| CPUID leaf 15H | Rejected. Not every CPU reports it, and QEMU's `qemu64` does not. |
| TSC-deadline mode | [ADR 0061](0061-atomic-waits-wait-sets-timers-and-clocks.md) decides against it. QEMU 8.2 and 11.1 do not emulate it without KVM. |

**Power-management timer.** Hardware-reduced ACPI has none. The extended address is usable if it is nonzero,
in I/O space, 32 bits wide at bit offset 0, with access size 0 or 3. If it is absent or not usable, the
kernel takes the 32-bit port field, if the timer length is 4. ACPI drops the old field only for an extended
one that the system can use. [ACPI 5.2.9] The port must be a multiple of 4 from `0x400` to `0xFFFC` and
outside `0xCF8` to `0xCFF`.

**PIT channel 2.** For each window: gate off and speaker off in port `0x61` with the other bits kept,
command `0xB0` (mode 0, binary), count `0xFFFF`, gate on. A reading is the latch command `0x80` and then the
low and the high byte. Afterwards the gate goes off again.

**One window**, the same for both sources:

1. Start the APIC timer masked, one-shot, from `0xFFFF_FFFF`.
2. Take a point: reference, APIC count, reference, eight times. Keep the closest pair. The point's reference is
   the first reading plus half the gap, all modulo the counter's width.
3. Wait until the reference has moved by `max(frequency / 50, 2000 * first_gap)`, capped at 0.5 s for the
   power-management timer (`1,789,772` counts) and 45 ms for the PIT (`53,693` counts, leaving ~10 ms before
   its 54.9 ms rollover), at most 2,000,000 reads. Take a second point.
4. The rate is `apic_change * reference_hz / reference_change` in 64 bits, rounded to nearest.

| Limit | Value |
| --- | --- |
| Window distance | `max(20 ms, 2000 * first_gap)`, capped at 0.5 s (power-management timer) or 45 ms (PIT). Fast machines stay at 20 ms. |
| Widest gap of a point | `max(20 µs, elapsed / 1000)`: at least 72 counts of the power-management timer or 24 of the PIT, growing up to 1,789 counts (~500 µs) at the 0.5 s power-management cap and 53 counts (~44 µs) at the 45 ms PIT cap |
| Invalid window | A wider gap, a change of 0, an APIC count of 0 or a change above half its range, a rate below 500 kHz, or the PIT's output pin high after the second point |
| Windows for each source | 12, invalid ones included |
| Success | The closest three valid rates so far differ by at most 0.1% of their median. The median is the rate. |
| Wait timed out | This source is dropped at once |
| Both sources fail | Logs one line naming each source's reason (absent, timed out, no agreement, or reads too slow with the smallest gap seen) before stopping with `NoClockReference` |

The pin only rejects a window in which the PIT ran out. A source that fails in any way leads to the next. If
both fail, boot stops. Deadlines, `sleep`, `time`, and the validity of certificates depend on the rate.

**What time means.** The tick stays the only monotonic clock, 100 per second in name, and never goes back.
`TICK_HZ`, `uptime`, `sleep`, `time`, and timeouts keep their meaning. The 0.1% is agreement inside one
calibration, not a proven clock error. It would be 86 seconds a day. The prototype's windows spread
by less than 0.006% within one boot. A lost tick stays lost, as today.

**Limits.** Without the "always running timer" bit in CPUID, the timer may stop in deep sleep states. [SDM
13.5.4] The kernel idles only with `hlt`, so work on deeper states has to check that bit.

## Message interrupts

Only the kernel writes an MSI capability or an MSI-X table.

| Owner | Does |
| --- | --- |
| `arch` | `message_interrupt()` returns an opaque binding or "no free vector". The binding gives an `InterruptMessage { address: u64, data: u32 }` and a delivery count. |
| `system/device-manager/pci` | Decodes and checks both capabilities, and programs and masks them with a message that it does not interpret |
| `kernel/src/devices/` | Holds the PCI lock around it, maps the MSI-X table, in thread or boot context |

The address is `0xFEE0_0000` with the boot CPU's ID in bits 12 to 19. The data is the vector. That means
physical, fixed, edge. [SDM 13.11] The handler adds one to the vector's counter with release
ordering, wakes the executor, and writes the EOI. A reader uses acquire ordering to sample the
count. For a kernel driver the handler touches no device.

A vector of a kernel driver belongs to one source until the next boot. A device can still have a message on
its way after the kernel masked it, and no register shows that. So nothing gives such a vector back. An error
after binding leaves the source masked or disabled, and its vector keeps counting.

**The vectors of an assigned device come back**, after its reset has been confirmed. For all sources
[ADR 0060](0060-device-access-from-user-space.md#interrupts) has changed four things since: a vector can be
used again, a stray message on a vector that was used once is counted, the handler takes the lock of the
source and masks one of a program at the second message, and MSI-X of an assigned device is turned on once,
with every entry masked. The mask is one write to the table of the device, and the handler still reads
nothing from it.

The caller quiesces the device's own interrupt sources and DMA before setup. The kernel refuses
other header types without writes. For a PCI endpoint, it sets INTx Disable and clears Bus Master
Enable before reading the capability list. With a valid list, it turns off both message modes
before selecting the requested capability and binding a vector. An invalid list leaves INTx
disabled and bus mastering off, with no writes to capability registers. A missing capability or
a failed bind leaves INTx, bus mastering, and both message modes off.

| Order | MSI | MSI-X |
| ---: | --- | --- |
| 1 | Quiesce the device, disable legacy interrupts and bus mastering, and validate the capability list. Turn off MSI and MSI-X, select MSI, and bind a vector. | The same, with MSI-X selected. |
| 2 | Mask the vector, if the capability has mask bits. | Memory decoding on. Set the function mask, MSI-X still off. |
| 3 | Set the number of messages to one. | Mask every entry. |
| 4 | Write the address, the upper address if it has one, and 16 bits of data. | Write address, upper address, and data of entry 0 with 32-bit writes. Read them back. |
| 5 | Bus mastering on. Turn MSI on. | Bus mastering on. Turn MSI-X on, function mask still set. |
| 6 | Unmask the vector, if it has mask bits. | Unmask entry 0, then clear the function mask. |

- Only MSI-X and an MSI capability with mask bits offer masking. Others can only be turned off.
  Masking an MSI-X entry in use and disabling an MSI-X source both read Vector Control back to
  flush the mask write. During setup, the message readback covers the initial table mask writes.
- Each message capability occurs once, the list has no loop, and each capability fits below
  offset 256. Ignore the low two bits of capability pointers. A masked pointer of zero ends the
  list, and a nonzero pointer below offset 64 is invalid. Neighboring fields keep their bits.
- MSI refuses an invalid message capacity and overwrites the previous message count with one.
  It clears extended message data enable when the capability advertises it.
- The table has 1 to 2,048 entries of 16 bytes. The table and the pending bits, 8 bytes for each 64 entries,
  lie inside memory BARs and do not overlap in physical memory. Accesses are aligned and 32 bits wide.

**Today's drivers** for block and network stay polled, as D4 says. Only the `apic` case uses message
interrupts at first. A normal image marks the code as unused by name.

**What user-space device access needs later.** [ADR 0037](0037-device-access-and-dma.md) gives a driver only
what it owns. So the driver never gets a page that holds part of an MSI-X table. The kernel masks a source on
delivery and the driver allows the next one, which MSI without mask bits cannot do. A device that can write
memory can also forge any vector. Only interrupt remapping prevents that.

## Failures

There is no fallback to the PIC and PIT. That would be a second interrupt path to test. A stop is a panic
through the console and the screen that names one of these errors:

| `InterruptError` | Cause |
| --- | --- |
| `NoAcpiRoot`, `UnsupportedAcpiRevision`, `BadAcpiRoot` | No address, revision below 2, any other rule for the RSDP or XSDT |
| `NoMadt`, `BadMadt` | No readable MADT, or one of its rules broken |
| `OutOfMemory` | No heap for a table, or no room for a device mapping |
| `NoLocalApic`, `LocalApicDisabled`, `X2ApicMode`, `BadApicId` | See "Controllers" |
| `BadControllerPage`, `BadIoApic` | A page or a version register against the rules, or overlapping ranges |
| `NoIoApicForCom1`, `ReservedCom1Flags`, `LevelCom1` | No I/O APIC covers it, a reserved polarity or trigger value, level-triggered |
| `DeliveryPending` | Step 3 |
| `TakeoverFailed` | Steps 2, 6, 7, 8, and 9 |
| `NoClockReference` | Both sources failed |

No stop: a reserved flag value in another line's override, a missing or bad FADT (PIT), a missing or bad
MCFG, and any fault in a table that the kernel does not use. A missing UART is no error either.

## Architecture interface

| Crosses the interface | Private to `arch/x86_64` |
| --- | --- |
| `start_interrupts(acpi_root: Option<u64>) -> Result<(), InterruptError>` replaces `start_timer()`. After success, a second call has no effect. After an error, boot has stopped. | Controllers, vectors, both tables, calibration |
| `TICK_HZ`, still 100 | Rate and mode of the timer |
| `message_interrupt()`, the binding, and `InterruptMessage` | How the message encodes CPU and vector |

New calls into common code, all in step 1 or step 12 with interrupts off: `memory::copy_firmware`,
`memory::mmio::map`, and `console::receive_interrupt`. New calls from interrupts: the wake after a message.

## Alternatives

- **The `x2apic` crate, 0.5.1.** It calls itself experimental and brings `raw-cpuid`, `paste`, and an older
  `bitflags`, for about ten registers.
- **x2APIC now.** A second register path that one test version cannot run.
- **Counting unexpected vectors.** Without a driver in user space, such a vector is a kernel or firmware fault.
- **Time from the power-management timer.** It avoids calibration error and lost ticks, but it changes the clock
  before the record that owns it.
- **Moving a kernel driver to message interrupts.** The drivers leave the kernel later.

## Consequences

- Boot depends on correct ACPI tables. On fast hosts, calibration adds at least 60 ms (three 20 ms
  windows), or about 250 ms for twelve windows. When slow port reads (such as nested VM exits) stretch
  windows to their caps, three agreeing windows take up to 1.5 s on the power-management timer, and the
  worst case across twelve capped windows on both sources (0.5 s power-management plus 45 to 55 ms PIT) is
  about 6.7 s before failing or succeeding on the last PIT window. A completely stopped clock drops after
  at most 2,000,000 reads on its first window.
- Every started CPU sets up its local APIC and timer. Only the boot CPU advances the clock.
  The kernel programs the I/O APIC during boot and routes device interrupts to the boot CPU.
- [ADR 0047](0047-kernel-architecture-interface.md) gives this work the bound on serial output. The
  framebuffer change already brings it, so nothing is added here.

## Implementation order

Step 1 stands alone. The others build on the framebuffer change. It also changes `boot/mod.rs`,
`arch/x86_64/boot.rs`, `arch/mod.rs`, `console/`, and `devices/mod.rs`. The change to system-call copying
also touches `memory/mod.rs` and `arch/mod.rs`. Paths without a root are under `kernel/src/`.

| Step | Content | Files |
| ---: | --- | --- |
| 1 | The parser with captured and hostile tables | `kernel/acpi-tables/`, `Cargo.toml`, `Cargo.lock`, `tools/check-layout.sh`, `docs/ARCHITECTURE.md`, `README.md` |
| 2 | Memory kinds, `acpi_root`, `copy_firmware`, the refusals in `mmio::map`. The framebuffer's physical range comes from translating its mapping. | `boot/mod.rs`, `arch/x86_64/boot.rs`, `memory/mod.rs`, `memory/mmio.rs`, new `memory/firmware.rs`, `tests/memory.rs`, `kernel/Cargo.toml` |
| 3 | The whole cutover in one change, so that the PIC and the APIC never both deliver, with the `apic` cases | `arch/x86_64/` (`interrupts.rs`, `mod.rs`, `pic.rs`, `testing.rs`, new `local_apic.rs`, `io_apic.rs`, `calibration.rs`, without `pit.rs`), `arch/mod.rs`, `boot/mod.rs`, new `tests/apic.rs`, `tests/mod.rs`, `kernel/Cargo.toml`, `tools/test-serial.sh`, `README.md` |
| 4 | MSI and MSI-X with their part of the case | `system/device-manager/pci/`, new `arch/x86_64/message_interrupts.rs`, new `devices/message_interrupts.rs`, `devices/mod.rs`, `arch/mod.rs`, `tests/apic.rs`, `tools/test-serial.sh` |

Each step updates the documents it makes wrong: [invariants](../invariants.md) A1, C1, D1, I1, I2, I6, and
P1, [Architecture](../ARCHITECTURE.md), [Development](../DEVELOPMENT.md), ADR 0034 "Until replaced", ADR
0047's rows for interrupts, timer, and boot data, and the status log. `tools/check-layout.sh` also refuses
`apic`, `local_apic`, `io_apic`, `x2apic`, and `IA32_APIC_BASE` in common code. Pure functions with
host tests make the calibration, routing, and table choices, with routing through the controller pin and
table choice in `acpi-tables`. The kernel builds the redirection entry. The `apic` case checks that
builder with synthetic input.

## Tests and evidence

`tools/test-serial.sh` maps the `apic` sessions to extra QEMU arguments by name, without a new table column.
`apic` runs with `-nic none -device edu -device e1000e`. The runner's host timeout ends a guest whose timer
is dead.

| Test | Shows |
| --- | --- |
| Host: captured tables | The same bytes from QEMU 8.2 and 11.1. One I/O APIC, no override for line 4, timer port `0x608`. |
| Host: one fault in each table, other checksums repaired | The named error or the documented skip for every rule and limit, for a cut at every byte, and no endless loop. Also different old and extended timer ports, and an unusable extended one. |
| Host: overrides for line 4 | Controller and pin selection, active low, "as the bus", reserved flags, and level trigger |
| Host: calibration with an injected clock | Wraps, a pause between reads, a pause of one PIT round, isolated bad windows, a stopped and a jumping source, no agreement |
| QEMU `memory` | `copy_firmware` refuses a device range, a reserved one, a gap, and overflow. `mmio::map` refuses firmware RAM and the framebuffer. |
| `apic`: takeover | Before step 6 the test leaves one vector in service and four pending, among them 32 and 240. All are counted, and both register sets are 0. Then: PIC masks `0xFF`, LINT0 and all pins but COM1's masked, no APIC error. |
| `apic`: rate | The divisor register, the mode, and the count have the expected values. Both sources agree within 0.5%. In one of three windows, 100 ticks take 1 s within 5% of the power-management timer. |
| `apic`: COM1 | A line from the harness arrives. With interrupts off, a byte sent in the UART's loopback mode to the masked pin is in the input ring after the production routing function, whose first read finds the pin unmasked. |
| `apic`: spurious | `int 0xFF` inside the timer handler, before its EOI, leaves the timer's in-service bit set |
| `apic`: `edu`, MSI | A refused MSI-X setup disables INTx and bus mastering without taking a vector. MSI then gets the first vector and delivers one interrupt for each raise, with the device status acknowledged between raises. |
| `apic`: `e1000e`, MSI-X | Entry 0, cause "other" through registers IVAR, IMS, and ICS. While masked, the pending bit is set and the count stays for 10 ticks. After the unmask it rises. The exact number is not checked. |
| `apic-pit`, `apic-no-reference`, `apic-no-acpi` | A test image that ignores the first source boots and passes the rate test. Ignoring both, or passing no root, stops with the named error and status 35. |
| Every test image | The timer handler checks that its in-service bit is clear before it lets the scheduler switch |
| `sched` and `input` on QEMU 8.2 and 11.1, then all x86-64 cases, debug and release | The new path under the old behavior |

The other stops for controllers are host-only tests of the checks, because QEMU offers no cheap way to cause
them.

| Change that must fail | Found by |
| --- | --- |
| Skip any one checksum, accept an entry of length 0 | Host tables |
| Ignore an override's number, polarity, or trigger | Host overrides |
| Leave the PIC open after the move, or LINT0 on ExtINT | Takeover |
| Drop the acknowledge loop, or the `nop` after `sti` | Takeover |
| Change the periodic divisor after calibration | Rate, by the register |
| Drop the timer's EOI, or move it behind the switch | The check in every image |
| Send an EOI for a spurious interrupt | Spurious |
| Leave out the emptying of the receiver, or do it before the unmask | COM1 |
| Skip the PCI command write before reading message capabilities | `edu`, on refused MSI-X setup |
| Write a wrong message vector, leave the MSI-X entry masked | `edu`, `e1000e` |

Evidence on 2026-12-29 comes from a throwaway prototype in a debug image, on arm64 macOS with QEMU 11.1.2
and in an Ubuntu 24.04 container with QEMU 8.2.2, both under emulation. Both gave the same results except
where noted:

- The timer case passed with the PIC masked. 20 ms windows gave 62.497 to 62.503 MHz with the
  power-management timer, and 62.496 to 62.505 MHz with the PIT in mode 0. A long pause in a window set the
  PIT's output pin, and the rate was nonsense, as expected.
- One vector in service and four pending ones were cleared by one acknowledge and one round of step 8.
- A loopback byte sent to the masked pin made no interrupt after the unmask and stayed in the UART. Without
  loopback, QEMU raises the line again after a short timeout, so a normal byte hides a missing first read.
- `edu` gave one interrupt for each raise. `e1000e` gave none while masked, one after the unmask, and two
  for a later command.
- 200 ticks took 1.9991 to 2.0009 s, and 100 ticks up to 1.011 s on a busy host.
- With `acpi=off`, QEMU 8.2.2 still passes a root, with an XSDT entry of 0 and no MADT. QEMU 11.1.2 printed
  nothing in 45 s. So the test image leaves out the root itself.

Not verified: real hardware, KVM, an AMD CPU, the assumption about cache types, more than one I/O APIC, a
level-triggered line, and a release build. The prototype has no choice between windows and no final checks.

## Sources

Checked on 2026-12-29.

- SDM: Intel [Software Developer's Manual, volume 3A](https://cdrdv2-public.intel.com/929359/253668-093-sdm-vol-3a.pdf), 253668-093, September 2026. Presence and address 13.4.2 to 13.4.4, uncacheable access 13.4.1, two mappings of one page with different types 14.12.4, state after a disable 13.4.7.2, errors and vectors 13.5.1 to 13.5.3.
- IOAPIC: Intel [82093AA data sheet](https://pdos.csail.mit.edu/6.828/2016/readings/ia32/ioapic.pdf), redirection entry, bits 12 and 16.
- ACPI: 6.5, the UEFI Forum's [source of chapter 5](https://github.com/UEFI/ACPI-Specification-Release/blob/ACPI_6.5/source/05_ACPI_Software_Programming_Model.rst) and [chapter 4](https://github.com/UEFI/ACPI-Specification-Release/blob/ACPI_6.5/source/04_ACPI_Hardware_Specification.rst), the timer in 4.8.3.3. MCFG is defined by the PCI firmware specification.
- UEFI: 2.11, [source of chapter 2](https://github.com/UEFI/UEFI-Specification-Release/blob/UEFI_2.11/source/02_Overview.rst), x64 platforms.
- BOOT: `bootloader-x86_64-uefi` 0.11.17, `src/main.rs` and `src/memory_descriptor.rs`. `bootloader-x86_64-common` 0.11.17, `src/lib.rs`.
- CRATES: [`acpi` 6.1.1](https://crates.io/crates/acpi/6.1.1) and [7.0.0-pre2](https://crates.io/crates/acpi/7.0.0-pre2), `src/lib.rs` and `src/sdt/madt.rs`.
- QEMU 8.2.0: [`ioapic.c`](https://github.com/qemu/qemu/blob/v8.2.0/hw/intc/ioapic.c#L153-L190), [`serial.c`](https://github.com/qemu/qemu/blob/v8.2.0/hw/char/serial.c), [`edu.c`](https://github.com/qemu/qemu/blob/v8.2.0/hw/misc/edu.c).
- The PCI specifications are not public. The layouts of MSI, MSI-X, and MCFG, the rule against MSI and MSI-X together, and the need for bus mastering are second hand. The prototype agrees with the first and the last on QEMU.
