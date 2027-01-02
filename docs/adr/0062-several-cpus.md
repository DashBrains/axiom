# ADR 0062: Several CPUs behind one kernel lock

- Status: accepted
- Date: 2026-12-30

## Decision and scope

Up to 8 CPUs run user threads at the same time. One lock, the kernel lock, serializes every change to
kernel objects. It is the present `OBJECTS` lock, taken for one step of a call and never for a whole
call. "A system call is atomic" becomes "a state change is atomic under the kernel lock".

[ADR 0034](0034-architecture-boundary-and-kernel-execution.md) asks for one lock that is not held across
a blocking path, a page fault, a pager wait, or a wait for another CPU, and for a switch that carries no
lock. This record keeps all of that and says how.

| Part | State |
| --- | --- |
| Ticket locks with ranks, one relax function, and the checker of debug builds, for one CPU | Built. The relax function answers access requests without taking a lock. |
| The lock of an interrupt source with rank 9, and the count that a handler raises before it wakes an idle CPU | Built with the interrupts of [ADR 0060](0060-device-access-from-user-space.md). The bit of a source is built with the wait sets of [ADR 0061](0061-atomic-waits-wait-sets-timers-and-clocks.md). |
| Step 2 of the [order of work](#order-of-work), for one CPU: the index of a CPU in its task register, a TSS and emergency stacks for each of 8 CPUs, `CR0.WP` and the PAT, the claim and the last step, the copy of the mark, the idle mask, and work for the kernel thread | Decided here and built |
| Step 3a, for one CPU: atomic copies and page-table entries, the two roots and the check before tables are freed, faults on old translations, and the longest holds | Decided here and built |
| Step 3b, for one CPU: the mark and the state of the process in holds that add something, queued endpoints, console output after the hold, and the input consumer | Decided here and built |
| An ended target, the life of an address space object, and waits at the target | Built for one CPU with [ADR 0063](0063-delegated-process-control.md). |
| File turns, open reservations, and the disk turn through restart | Built. The shell keeps the disk turn through CPU halt and reset. |
| Start of other CPUs, nudges, and the halt for panic and reboot | Built on x86-64. |
| Confirmation after taking away page access | Built on x86-64 for unmap, protect, device register withdrawal, and direct I/O port grants and withdrawal. The counters and memory-order models are in `cpu-state`. |
| Kernel thread waits | Kernel diagnostics use a bounded ring. Console, disk, and peer waits advance independent work. FAT32 grows a file in disk turns, and device withdrawal polls for replies between reset rounds. |
| [COM1 receiver](#serial-receiver-before-secondary-scheduling) | Built on x86-64. Claim, read, return, and transmit status polling can run on any CPU. The boot CPU takes COM1 interrupts. |
| User scheduling on secondary CPUs | Built on x86-64. Each started CPU takes user threads from the shared table and has its own idle context. |
| Everything else below, unless a row names other work | Decided here, not built |
| Run queues for each CPU, and finer locks | Later, with the performance gate, if its measurements ask for them |
| Affinity, CPU limits, classes, and which wake takes the CPU from a program | Later, with jobs and quotas in the Service boundary stage |
| The `syscall` entry, without data relative to `gs` | Built on x86-64 with [ADR 0050](0050-exceptions-and-foreign-execution.md#syscall-without-swapgs): per-CPU entry stubs, per-CPU `IA32_LSTAR`, and `IA32_STAR`/`IA32_FMASK` comparison at secondary bring-up. |
| All of this on ARM64 | Later, with ARM64 user mode in the Service boundary stage |

CPUs that come or go after boot, NUMA, x2APIC mode, and stopping the tick of an idle CPU are not
included. No system call is new, and none changes its arguments or results.

## Terms

| Term | Meaning |
| --- | --- |
| Hold | The time between taking the kernel lock and releasing it |
| Boot CPU | The CPU that the firmware started. It has index 0. |
| Nudge | An interrupt from one CPU to another. It carries no data. It says that there is something to look at in memory. |
| Confirm | A CPU says that it has dropped its old translations |
| Turn | The right to use a file or the file system. A thread waits for it asleep. |
| Claimed | A thread is claimed by a CPU while that CPU stands on its kernel stack |
| Mark | A thread has to stop. It unwinds and stops at its return to user mode. |

## What one CPU guaranteed

| Guarantee today | Where it is used | The rule that replaces it |
| --- | --- | --- |
| Kernel code runs until it gives up the CPU, so several holds in a row look like one. | `spawn`, `open`, file calls, `close`, thread calls, release of queues, restart | Each hold finds its objects by ID again and checks what it relies on. A result that must stay true is reserved or marked. |
| A lock is free whenever a handler interrupts ring 3, and nobody waits for one. | Every lock | The [lock order](#lock-order), checked in debug builds |
| Interrupts off means that nobody else acts. | Park, idle, the switch, input, the CMOS clock | Interrupts off only keeps out this CPU's handlers. Shared data needs a lock or an atomic protocol below. |
| The thread that leaves the CPU is off its stack before anyone looks. | Switch, reaper | The claim, see [The switch](#the-switch) |
| Clearing an entry and flushing one CPU ends an access. | Unmap, protect | [Confirmation](#taking-access-away) by every CPU, without a lock |
| User memory does not change during a copy. | Copies in and out | [Copies](#copies-of-user-memory) use one instruction for each byte, and each aligned word is whole. Each record is copied once, as today. |
| A thread in user mode has no mark that it has not seen. | End of a process | Every return to user mode looks, and a mark nudges the CPU of the thread. |
| A fault without a change of the mapping is real. | Page faults | The handler looks at the record of the mapping first. |
| There is one current thread, one TSS, one idle loop, and one tick. | Scheduler, `arch` | One of each for each CPU. Only the boot CPU advances the clock. |

## The kernel lock

### What it covers

| Under the kernel lock | Under a lock of its own, or none |
| --- | --- |
| The arena, all handle tables, processes, thread objects | Thread states, wake flags, marks, and a copy of the open port ranges: the scheduler lock |
| Records of mappings, and the page-table entries of programs | Frames and kernel page tables: `MEMORY`. The kernel heap: its lock. |
| Channels, queues, calls, and lists of waiting threads | Console and screen: their locks |
| Owners and waiting threads of turns | The file system and the disk: the turn |
| Every change that combines these with a row on the right | The reaper's list, kernel stack slots: small locks that are taken inside a hold |
| | Data of one CPU, ticks, and confirmations: atomics. The input ring has atomic indices, a receiver lock for the producer, and an input lock for the consumer. |

The scheduler keeps its own lock because the timer needs it, as [ADR 0048](0048-jobs-and-quotas.md) says.
No interrupt handler takes the kernel lock. Code that runs after a handler has acknowledged an interrupt
from ring 3 is in thread context, because no kernel code was interrupted.

### Where it is taken

| Point | Rule |
| --- | --- |
| Entry to the kernel | No lock. A call first decodes its arguments. |
| A round of a call | One hold: remove old registrations, check the mark, the handles, the buffers, and the state, then take effect or register. |
| A hold that adds a thread, a handle, or a mapping, or starts a thread | It refuses a caller with a mark. The functions that create and start a thread also refuse a process that has ended. Else a thread could start after its process was ended, and nobody would mark it. [Where each one looks](#marks-and-ends-in-a-hold) is below. |
| Copy from and to user memory | In the hold that checked the pages, through the physical alias. Taking a page away needs the lock, and its frame is freed only after a later confirmation. |
| Device work, console output, cleanup of destroyed objects | Without the kernel lock. `console_write` copies its bytes in the hold and prints them afterward. |
| **Handoff: park** | The last hold registers the thread. It is released. Then the thread takes the scheduler lock once, for its last look and for the switch. |
| **Handoff: wake** | The waker changes the state and takes the waiting threads off the object in one hold, sets their wake flags under the scheduler lock, and nudges idle CPUs. |
| **Handoff: exit** | A hold sets the marks. Each thread stops at its return to user mode with no lock. The reaper takes it only when no CPU claims it. |
| **Handoff: taking access away** | A hold marks the range, and further ones clear entries. The wait for the CPUs has no lock. Later holds free the frames and remove the mark. |
| Switch after choosing a thread, idle loop, return to user mode | The switch and idle path carry no lock. A pending port renewal reads the claimed slot's range copy before the final mark check on return to user mode. See [Direct ports](#direct-ports). |

### How it is built

All locks become ticket locks from the `spin` crate that the kernel already uses (feature `ticket_mutex`,
with `use_ticket_mutex`, without which the crate does not build). They serve CPUs in the order in which
they came, so a spinning CPU waits for at most one hold of each other CPU. Every lock spins with one
relax function. It answers a request for confirmation, which needs no lock and little stack. So a CPU
that spins with interrupts off still confirms. Ticket locks do badly when a hypervisor stops the CPU that
is next in line, and all waiting CPUs read one cache line. With 8 CPUs both are accepted until measured.

### The longest holds

A CPU that waits for the kernel lock also waits for whatever its holder waits for. So `MEMORY` counts.

| Work in one hold | Size | Instructions in release | In debug |
| --- | --- | --- | --- |
| Entries that a change of a mapping writes | 512 | 53,000, for a protect | 1.2 million |
| The same for a protect over 256 mappings of one page | 256 | 107,000 | 1.7 million |
| Page tables for a new mapping or a protect, prepared for the whole range at once | Up to 514 tables, about 2 MiB to clear | 414,000 | 2.4 million |
| First hold of a full-window protect that also prepares page tables | 256 mappings and 514 new page tables | 464,850 | Not measured for the combined hold |
| One message | 8 KiB | Below 30,000 | 371,000 |
| A ticketed memory copy | 8 KiB, unaligned across three pages on each side | 5,941 for a read, 5,940 for a write | 82,048 for a read, 82,052 for a write, without debug info |
| The load of one segment of a program, under `MEMORY` | Up to 120 pages, 480 KiB, in one copy | 67,000 | 153,000 |
| Memory for an object, under `MEMORY` | 64 frames to clear, 256 KiB | 42,000 | 90,000 |
| Release of a large object, under `MEMORY` | 4,096 of 131,072 test frames | 529,000. All in one hold took 18.5 million. | 3.2 million |
| Release of a dense native address space, under `MEMORY` | 32 of up to 515 tables, with 512 entries each | 137,000 on the original walk. All in one hold took 2.6 million. | 1.7 million |
| Release of a sparse wide address space, under `MEMORY` | 32 private tables and at most 2,048 parent slot visits per hold | 171,960 in the 515-table fixture | 1,963,132 without debug info, 2,394,677 with debug info |
| A round of `wait_set_wait` | 128 looks, and 64 events with 2 KiB to copy. Before that, one entry for each interrupt that has its bit set | 125,000 with timers that are due, and 56,000 with channels. 260,000 with 190 interrupts, [calculated](#a-round-with-interrupts) | 3.1 million, and 0.9 million. Not measured with interrupts |
| A change of one object with sets, such as a send | A walk of 128 entries, and one wake of up to 32 threads | 33,000 for 112 entries and 28 threads | 400,000 |
| A send or a call that moves 8 channel ends | Walks of 2,176 entries together | Not measured at this size. The row above says 600,000. | 8 million, in the same way |
| A `process_install` that fills the last eight slots | Eight moves from a full caller table, with no wait set entries | 49,061 | Not counted |
| The same install with eight watched readers losing `READ` | 1,984 wait set entry visits across both ends, with a full caller table | 287,291 | Not counted |
| The end of a process | First 15 threads that never started. Then 256 handles, without a walk. Then in each hold 64 entries of a set, or one end with 128 entries. The same for a process that never had a live thread. | 41,000 | 570,000 |
| A `close` or another call on one handle | A set or a process that goes onto the list of the reaper, or one end with its entries | 64,000 | 510,000 |
| An `open` with create | The longest hold in a RAM file create, including reservation and publication of the slots | 4,214 | 44,009 |
| A hold that changes a file turn | One turn queue, with a place per scheduler slot; marked waiters are batched in groups of 16 | 314 unmarked; 203,625 with 1,024 marked waiters | Not counted |
| A `WaitList` drain at 1,024 waiters | One list (`wake_all`), or up to five lists with per-slot wake deduplication (`wake_all_many`) | 140,136 for one list; 201,372 for channel `mark_closed` across two lists (2,046 links, max per thread) and 247,422 across three lists (3,069 links); 201,366 for a closed fault port (2,046 links) | Not counted |
| A bounded word wake or mapping end at 1,024 waiters | At most 64 nodes per hold under `OBJECTS` | 19,734 private wake; 28,704 shared wake; 24,539 mapping end | Not counted |
| `promote_ready_waiters` under `SCHEDULER` at 1,024 waiters | Capped at 64 promotions per hold; scans up to 1,024 non-ready waiters | 15,224 timed expired / 77,803 scan; 16,384 polled ready / 96,224 scan | Not counted |
| `process::end`, `handles_changed`, and `set_ports` with 1,024 slots | Up to 256 live threads of one process in 16-member batches (`wake_handle_waiters` skips `Block::Word` in O(1)) | 3,953 for 16-thread `process::end` (137,188 to wake 1,000 settled waiters); 838 for 16-thread `set_ports`; 256-thread batches stay below 90,000 (calculated) | Not counted |
| The taking of a device, under `PCI` | A few registers, and the object of the device | 46,000 | 510,000 |
| `device_start`, under `PCI` and `OBJECTS` | One read of the device for each entry of its MSI-X table, up to 2,048. The program does not choose the number, but whoever assigns the device chooses the device. | 1,300 for 12 entries, 35,900 for 2,048. A read of a device takes longer than its instruction, so the time counts here, [see below](#device_start-before-a-second-cpu). | Not counted |
| `device_pin`: the checks, one reference, and the copy of the addresses to the program | 512 pages, so 4 KiB of addresses | 17,000 | 377,000 |

[ADR 0068](0068-growing-handle-tables.md) replaces the fixed handle-table
bound with one backing growth per admission hold, table-local rights
withdrawal, and handle cursor scans of up to 256 slots each.

The rows on wait sets and on the end of a process are from
[ADR 0061](0061-atomic-waits-wait-sets-timers-and-clocks.md#together-with-several-cpus), which also lists
the shorter ones. These came later:

- The install rows use QEMU instruction counting. With a created target, at most 31
  processes can have wait set entries. Eight moved readers visit up to 992 entries
  during removal and 992 on their peers during notification.
- Two ordinary QEMU boots, measured with the ACPI timer, sampled six such installs each.
  Their first samples took 1.254 ms and 1.422 ms. The other samples took 0.326 to
  0.429 ms.
- One step of the withdrawal of registers and one step of the reset of a device stayed below 30,000
  instructions in the cases that use them.
- The first hold of a protect over 256 mappings takes 38,000. For registers it also reads the state of their
  device. That was not measured with 256 mappings of registers.
- The release of one pin of a device takes fewer than 1,500, and 17,000 in debug. A device has up to 32, and
  each goes in a hold of its own. An object that goes with its last pin frees its frames in the groups of the table.
- The look for a claim on the console walked all 1,024 objects. It reads one number now.
- A `write` to the console copies up to 1 KiB in its hold. The serial port is written after it, with only the
  lock of the console, which an empty `write` does not take. A byte takes 0.26 ms at 38,400 baud, and a
  newline goes out as two bytes. So one `write` takes up to 0.27 s without newlines, and 0.53 s with only
  newlines. The lock is served in turn, so a CPU that prints can wait for a `write` of each other CPU,
  [see below](#console-output). These times are calculated.

**The rule.** A hold that a program can make longer than about 1 ms in release is split, and the others stay
as they are. `device_start` is the exception described below. Two others were longer. The release of
131,072 frames took 9.8 ms. The release of an address space with all its page tables took 1.3 to 1.8 ms. Now
each hold of `MEMORY` gives back 4,096 frames in 0.3 ms, or 32 page tables in about 0.1 ms.
Preparing 514 page tables alone took 0.7 to 1 ms. The combined hold that also checks
256 mappings for a protect had a median of 0.97 ms and a range of 0.97 to 1.33 ms in
16 release samples. Those samples used QEMU's ACPI power-management timer with
ordinary elapsed time. A split would first need a promise of the frames for the
tables, as a memory object has one, because G4 says that a refusal for a missing
frame has no effect.

**The method.** A probe in a scratch copy of the kernel read the time-stamp counter when a lock was taken and
released, and kept the longest hold for each place in the code. One run counted instructions (QEMU's
`-icount shift=0,sleep=off`, where the counter moves by one for each instruction), and another one
measured time. Both ran on an arm64 Mac with QEMU 11.1.2 and its software emulation. These are limits of the
numbers:

- An instruction of the emulator is no measure of real hardware, where the misses of caches count. A
  release kernel ran about 2,000 instructions in a microsecond here.
- In time, any hold can show 1 to 3 ms once, because the emulator translates new code then, or the host
  runs something else. The numbers of instructions do not have this, so they decide.
- A write that lets a device answer to its addresses makes the emulator build its map of memory again, which took
  up to 2 ms under `PCI`. It is one write to a register, and no program can make it more.
- In debug a group of 512 entries takes 1 to 2 ms, a group of frames or tables about 3 ms, and the 514 page
  tables about 5 ms. The limit is for release.

### Confirmation measurements

The initial page-access confirmation case used eight CPUs and the same time-stamp probe at lock acquisition
and release, and around the confirmation loop. With QEMU 11.1.2 and
`-icount shift=0,sleep=off` in single-threaded TCG, the longest wait counted
911,063 instructions and the longest hold counted 59,018 instructions under
`MEMORY`. In multi-threaded TCG with elapsed time calibrated by the ACPI
power-management timer, the longest wait was 5.46 ms and the longest hold
was 1.79 ms under `OBJECTS`. The case includes an intentionally held lock
and delayed replies. These are observations for that case on an arm64 Mac.

### A round with interrupts

The original look at an interrupt or a device took `PCI` and searched the list of functions, of which the
kernel knows up to 128. An interrupt also took the lock of its source. The look returns the count for the event,
so a round looks once at each entry. That implementation was measured in release with two disks and all ten
interrupts that they can have, and with 11 functions, of which the disks were the last two:

| Part of a round | Instructions |
| --- | --- |
| A round without entries | 1,121 |
| One interrupt with its bit set, which goes onto the ready list | 293 |
| One look at an interrupt | 553 |
| One event of an interrupt, beside its look | 381 |
| The state of a device alone, which is part of the look | 44, and 7 more for each function before it |
| The whole round with ten messages and ten events | 13,393 |

The most follows from these. There are 190 vectors for devices, so 190 bits, then 128 looks and 64 events. With
128 functions and every device at the end of the list, a look costs 840 more. Together that is 260,000
instructions. The wake of up to 32 threads comes on top once and is less than the 33,000 of the row on a change of
one object. The round with ten events took at least 22 µs, so 1.6 ns for each instruction. At that speed the
largest round was estimated at 0.4 ms before accounting for contention on `PCI`.

A reset step holds `PCI` without `OBJECTS`. The registry publishes a device's assignment identity and
state in one atomic value. An `interrupt_wait` or wait-set round reads that value under `OBJECTS`, then
reads the source under its own lock if the device is running. A reset step does not change the publicly
visible device state. The kernel publishes that change in the hold of `OBJECTS` that settles the reset.
The same look can serve a device entry even if a different function is doing slow PCI work.

### `device_start` before a second CPU

`device_start` holds `OBJECTS`, and inside it `PCI`, while it turns the device on. It writes to the registers
of the device and reads the control word of every MSI-X entry. A release kernel was measured in emulation with
28 starts for each size. The time-stamp counter ran at 1 ns for each step, which a wait of 200 ms confirmed.

| Entries | Least | Median | Most | Instructions |
| --- | --- | --- | --- | --- |
| 12 | 0.54 ms | 0.70 ms | 2.8 ms | 1,150 |
| 2,048 | 0.83 ms | 1.29 ms | 5.5 ms | 35,753 |

These are for `PCI`. The hold of `OBJECTS` was 5 to 34 µs longer in all but two starts, and has 150 instructions more.
Most of the time with 12 entries goes into the writes that let the device answer and send, where the emulator
builds its map of memory again. The rest of the entries adds about 0.3 ms at least. On hardware each read
waits for the device. That was not measured.

The hold stays whole. Dividing the table into groups would leave the configuration writes that dominate
the time in one hold and add a state to reconcile with stop and process teardown. The kernel thread's
idle look reads the published reset deadlines with interrupts off. It takes `PCI` to perform device work
with interrupts on. Calls that actually access the registry or configuration space can still wait for the
hold. The measurements above describe the same device work before and after the idle look changed.

### Lock order

A CPU takes a lock only if it comes later in this list than every lock it holds. A6 changes to this.

| Rank | Lock | Notes |
| --- | --- | --- |
| 1 | `RUNNING` of the boot services | |
| 2 | The kernel lock | |
| 3 | `PCI` | As in [ADR 0060](0060-device-access-from-user-space.md) |
| 4 | `NET` | |
| 5 | `MEMORY` | |
| 6 | The kernel heap | |
| 7 | Scheduler, kernel stack slots, reaper lists, locks of test kernels | One at a time |
| 8 | Input consumer, console, screen | One at a time |
| 8.5 | Console diagnostic ring | The producer releases it before output. The panic reader takes no lock. |
| 9 | The COM1 receiver or one MSI-X source | Always with interrupts off. A returning handler can take only a rank-9 source lock. |

A thread that waits for a turn or for a confirmation, parks, switches, or returns to user mode holds none
of them.

**Checker.** In debug builds each CPU keeps the ranks it holds. A lock out of order, a lock held at one
of these points, and any lock other than an interrupt source inside a handler are panics that name both locks. "This CPU
does not hold the lock" replaces the question whether anyone does, which the tests ask today. Release
builds contain none of it.

## Data of each CPU

One block for each CPU holds its index, APIC ID, current thread and process, the slot of the thread that
it is leaving, idle context, TSS, the two roots and the counters below, the port ranges that are open in
its bitmap, and its count of ticks.

**A CPU finds its block through the task register.** The GDT has one TSS descriptor for each CPU, and
`str` returns the selector that this CPU loaded. The instruction reads a register, needs no memory, and
is right in every handler, also in an NMI. A program can read its CPU in the same way. ADR 0061 carries
the decision whether the kernel stops that.

The usual way is `gs` with `swapgs` at each entry. It needs an assembly stub in front of every handler,
and gains an entry that finds its stack without help, which only the `syscall` instruction needs. So `gs`
stays with the program, and so do step 4 of the switch in
[ADR 0059](0059-threads-thread-local-storage-and-vector-state.md) and the check in
`tools/check-vector-use.sh`. [ADR 0050](0050-exceptions-and-foreign-execution.md#syscall-without-swapgs)
gives that entry a stub for each CPU instead, which finds its stack at a fixed address.

**Before the task register is loaded** the index is 0. On the boot CPU a flag says so until its own
`ltr`, because the firmware can leave any selector there. The console takes its lock in that time. It
uses the block of CPU 0, which is static and starts empty, and so does a panic, which finds no other CPU
to halt. Another CPU takes no lock, prints nothing, and has no panic before its `ltr`. If something is
wrong there, it halts.

Kernel code is not preempted, so the index stays valid until the thread gives up the CPU.

Before starting the other CPUs, give each one a current slot value outside the scheduler table.
This value must differ from the kernel thread's slot and the disk's no-owner sentinel
(`usize::MAX`), so an idle CPU cannot appear to own the disk turn.

Today the block holds the current thread and process, the slot of the thread that the CPU is leaving, and
in debug builds the locks that it holds. It also saves the secondary's idle stack pointer and last
user slot. The APIC ID, idle stack top, and local tick count are in the
startup row. The TSS has its own table with the same index. The claims are under the scheduler lock.
The two roots of each CPU are in one table of the crate `cpu-state`, next to the counters, because
another CPU reads both together. The kernel uses the request counters to confirm access removal,
and the scheduler keeps a copy of the open port ranges for bitmap renewal.

| Item | Rule |
| --- | --- |
| GDT and IDT | One of each, shared, not changed after boot except for the busy bits. The GDT needs 22 places, because a TSS descriptor takes two. |
| TSS | One for each CPU, with `RSP0`, the emergency stacks, and the port bitmap of ADR 0060 |
| Emergency stacks | 20 KiB for a double fault and 20 KiB for an NMI, on each CPU. An NMI during a double fault would otherwise overwrite its stack. 20 KiB more for a debug trap and a machine check, which [ADR 0050](0050-exceptions-and-foreign-execution.md#the-x86-64-entry) has added. |
| Idle stack | 16 KiB with a guard page for each CPU but the first, mapped before the kernel half freezes |

For 8 CPUs these stacks and the bitmaps take 656 KiB. **The limit of 8** bounds this memory and the loops
over all CPUs. It is one constant.

## Starting the CPUs

This is built on x86-64. The secondary CPUs stay out of the scheduler's idle mask until they can run
threads. Each has a current slot for its idle context, distinct from the kernel thread and the disk
turn's no-owner value.

1. **Find.** The kernel reads the processor entries of the MADT, types 0 and 9. It takes entries that are
   enabled, have an ID below 255, and are not the boot CPU, in table order, up to the limit. It skips a
   second entry with the same ID, and entries that can only come online later. The log says how many CPUs
   were found, used, and skipped.
2. **Reserve.** `memory::init` takes five free frames out of the allocator before it hands out any frame:
   the start page below 1 MiB, the top page table below 4 GiB, and three more page tables anywhere. If
   one of them is missing, one CPU runs, and the log says so.
3. **Prepare.** The start tables map the start page at its physical address, readable and executable and
   not writable, and share the kernel half. The kernel writes the page **once**, through its physical
   alias, which is not executable. The page is the same for all CPUs and does not change between them.
   The segment descriptors in it have their accessed bit set, because the CPU would otherwise write it.
   Each CPU writes the complete `CR0` and `CR4` settings the kernel uses, including
   write protection, PAE, x87, SSE, and machine checks where supported. Clearing PGE
   flushes any inherited global translations. The kernel uses four-level paging.
   An entry with LA57 already enabled fails explicitly because long mode forbids
   turning it off while paging is active. The kernel sets the PAT to its reset value,
   0x0007040600070406, and requires PAT support. The boot CPU fills one row for each
   CPU with its APIC ID, index, idle stack, TSS, and the state below.
4. **Start one CPU at a time.** Its state becomes "starting". Then INIT, 10 ms, start-up interrupt, 200
   microseconds, and a second start-up interrupt if the state is still "starting". The local APIC timer
   measures the short waits. Before and after each command the sender polls the command
   register for a clear delivery-pending bit, with a limit on reads. If the bit remains
   set, the boot CPU tries to give up the startup. The driver sets ICR Level (bit 14)
   for every command it issues. Intel specifies assertion except for INIT deassert. AMD defines bit 14 as
   the assert level and permits either value for these edge and startup commands.
   See [Intel SDM Vol. 3A §13.6.1](https://cdrdv2-public.intel.com/874240/325462-090-sdm-vol-1-2abcd-3abcd-4.pdf#page=3571)
   and [AMD APM Vol. 2 §16.5, table 16-4](https://www.cs.wm.edu/~smherwig/readings/manuals/amd/sdm/amd64_arch_programmers_manual-vol2-system_programming.pdf#page=702).
   The hardware does not repeat a start-up interrupt.
5. **Enter.** The CPU goes from 16-bit code to 32-bit protected mode, as Intel's sequence asks. It checks
   for PAE, MSRs, long mode, and no-execute before enabling them. It sets `CR4.PAE`, `CR3`, and `EFER`,
   then enables paging with write protection. It jumps to 64-bit kernel code that uses no stack yet.
6. **Win its row.** It reads its ID from its local APIC, finds the row with that ID, and changes the
   state to "entered". If there is no such row, or the change fails, it halts. Only then does it use its
   stack. It loads the kernel's own tables, the GDT, the task register, and **after that** the IDT, whose
   gates for a double fault, an NMI, a debug trap, and a machine check need the TSS.
7. **Compare.** It sets up its CPU registers and compares them with the boot CPU's.
   It also checks its APIC version register against the boot CPU's value before writing
   the LVT entries or starting the timer. The boot CPU prints the result from the row.
8. **Report.** It looks at the [panic word](#panic) and changes its state to "up" or "differs". If it is
   "up", it begins the scheduler's idle steps. Otherwise, or if the change fails, it halts.

| State | Next | Who changes it, and when |
| --- | --- | --- |
| None | "starting" | The boot CPU, when the row is complete, before INIT |
| "starting" | "entered" | The CPU, before it uses its stack |
| "entered" | "up" or "differs" | The CPU, when it reports |
| "starting" or "entered" | "given up" | The boot CPU after 1 second without a report, or the CPU that stops the machine for a panic or a restart |

Each change after the first is one compare-and-swap. The last one is tried again if the CPU went from
"starting" to "entered" meanwhile. No state follows "up", "differs", or "given up". The row of the boot
CPU starts as "up", so a panic on another CPU halts it too.

The stack and TSS of a CPU that was given up belong to nobody else. The second is far above the 100 ms of
the manual's example, because a busy host can hold back a virtual CPU. **If every CPU has reported, equal
or not, the five frames are cleared and given back. If one was given up, they stay reserved until the
next boot**, because it can still run on them.

On entry to high kernel code, the CPU loads the permanent kernel root before it uses its idle stack.
It publishes that root after installing its TSS and the final IDT. That leaves no secondary walking
the temporary tables once all of them have reported.

W^X holds as soon as paging is on. Before that the CPU has no page permissions. An exception or an NMI
between the switch to 64-bit mode and the load of the IDT has no defined result. This window is accepted:
maskable interrupts are off, the kernel sends no NMI to a CPU that has not reported, and only the
hardware could.

**What has to be equal:** `CR0`, `CR4`, `EFER`, and `IA32_PAT` after the setup; `IA32_SYSENTER_CS`,
`IA32_STAR`, and `IA32_FMASK` for `syscall` ([ADR
0050](0050-exceptions-and-foreign-execution.md#syscall-without-swapgs)), while `IA32_LSTAR` differs on
purpose per CPU; the CPUID features that
the kernel or its programs use, the `MXCSR` mask, `RDRAND`, and the address widths; the mode and address
of the local APIC. A CPU that differs halts, and the others go on. The memory type registers (MTRRs) are
not compared. The firmware must set them alike, see [Not checked](#not-checked). The kernel clears
`CR4.DE` on both the boot CPU and secondaries. QEMU's UEFI firmware left the bit set on the boot CPU.
The kernel enables no I/O breakpoints. A CPU whose local APIC cannot be read at the shared address
halts without claiming a row. The boot CPU reports that as a missing report.

**Timers.** The rate is measured once, on the boot CPU, and used by all. An error on another CPU makes
only its time slices longer or shorter, because the boot CPU alone advances the clock. An idle CPU whose
tick came just before sees a passed deadline one tick later, which is allowed. A program gets no promise
that the time stamp counters of two CPUs agree. xAPIC mode stays, as
[ADR 0055](0055-x86-64-interrupts-and-acpi.md) says, because eight CPUs need no ID above 254.

## Interrupts between CPUs

| Interrupt | Vector | Who sends it |
| --- | --- | --- |
| Nudge | 242 | Wakes, marks, work for the kernel thread, requests for confirmation |
| Halt | NMI | The CPU that panics or restarts the machine |

There is one vector because the reason is always in memory first. The nudge handler acknowledges the
interrupt and answers pending confirmations. The local timer can answer a missed nudge. After a nudge
from ring 3, the normal return to user mode looks for the mark. After a nudge from `hlt`, the idle loop
looks for work. The sender writes the command register with interrupts off, after the delivery status
bit clears.

Two nudges can become one, and one can come late or find nothing. Neither does harm, because the handler
looks at everything. If a nudge is lost, the target looks at its own next tick, at most 10 ms later.

## Scheduling

**Shared slabs and queues for all CPUs.** User slots live in nonmoving 16-slot heap slabs behind one
scheduler lock, starting with one boot slab and growing up to 64 slabs (1,024 slots). Programs remain
capped at 32 live threads by the fixed ring-0 kernel stack pool until dynamic kernel stacks land. Every slot
carries a generational `ThreadPlace` (`u64`: 16-bit index and 48-bit generation starting at 1). Slots
never retire; at 10,000 thread starts per second on one slot, exhaustion takes 892 years. Per-CPU
claims in `cpu-state` hold active and leaving `ThreadPlace` values and require an exact generation
match on lookup and release. Four intrusive queues (`runnable`, `timed`, `polled`, `stopped`) replace
table scans: newly ready and yielding threads append to `runnable`, and `choose` promotes up to 64
ready polled waiters and expired timed waiters per hold before popping the head of `runnable`. When a
hold hits that 64-waiter cap, the seen epoch and earliest deadline stay unadvanced so the next switch
promotes the rest without a new signal or tick. Every thread ahead of
a ready thread runs at most one tick before moving behind it, so no runnable thread starves. The
kernel thread stays outside `runnable` and runs on the boot CPU whenever `runnable` is empty, a tick
has elapsed since it left, a stopped thread awaits reaping, or the boot CPU has run as many user turns
as there are live slots. A thread changes its CPU only if there are more ready threads than CPUs, if
it slept, or once to leave the boot CPU to the kernel thread.

**Walks only after a signal or a deadline.** `choose` walks `polled` only if the signal count changed
or a future deadline in it arrived. Console input and interrupts store their state first and then raise
the count, and the walk reads the count first, so a signal during a walk causes the next one. A waiter
that a CPU is still leaving is not promoted by the walk. `switch::finish` looks at its condition and
promotes it, so a deadline of such a waiter that has passed asks for no further walk. A promoted waiter
whose signal another thread took goes back to its queue with its deadline. A change of a driver's port
grants reaches only the live threads of that driver, because no other slot carries them.

**Intrusive waiter lists.** Address-space page and word waits, memory-object word waits, processes,
threads, fault ports, devices, interrupts, channels, and wait sets hold their waiters in a FIFO `WaitList`
backed by `MAX_WAIT` prepaid `WaitLink` nodes inside each `ThreadSlot`. Each link is guarded
strictly by the lock owning the list it is in (never `SCHEDULER`). A thread assigns each
registration a distinct link slot and withdraws it under the owner's lock before reusing the slot or
stopping; destroyed objects drain their lists under their own lock before freeing storage. `wake_all`
and `wake_all_many` unlink and wake in fixed 16-place batches (128 bytes on the stack in uninlined
frames) and compare exact `ThreadPlace` generations; `wake_all_many` uses a 128-byte slot bitmap so
multi-list drains (`mark_closed`, closed fault ports, address spaces, and thread teardown) wake each
thread at most once. Because every 1,024-waiter drain stays below 250,000 instructions in release
one-vCPU instruction counts (140,136 for one list; 201,372 for channel `mark_closed` across two lists
and 201,366 for a closed fault port), these drains stay in one hold. `wait_set::add` releases `Pair`
before waking `WaitSet::waiters` while keeping `OBJECTS` held. Shared word wakes walk the memory
object's FIFO list under `OBJECTS`, taking each matched waiter's `Space` lock one at a time to unlink
its space link.

| Topic | Rule |
| --- | --- |
| Kernel thread | It runs only on the boot CPU, in its round, and is that CPU's idle context. S3 stays. |
| Other CPUs | They have an idle context that is not in the table. It has the kernel's root loaded. |
| Preemption | Each CPU's own tick, and only in ring 3 (S1) |
| A wake | It goes to idle CPUs if there are any. If not, the thread waits for its place in a round. It takes the CPU from nobody. This also answers the question of ADR 0060 about device interrupts, until classes exist. |
| Accounting | Each CPU charges its tick to its own thread, with atomics. A CPU limit counts the time on all CPUs. A job can go over it by one tick for each CPU, which ADR 0048 already carries as a debt. |

### The switch

The scheduler lock is released before the switch, as ADR 0034 asks. A claim takes its place.

1. **One hold of the scheduler lock** takes the last look at the old thread, gives it its new state,
   chooses the next thread, and claims it. If the old thread is parking and its wait is over, it goes on.
   The next thread is never the old one. If no other thread is ready, an old thread that can run goes on
   without a switch, and otherwise the CPU goes to its idle context. The old thread stays claimed, and
   its slot goes into the block of this CPU as the one that is **left**.
2. Without a lock, with interrupts off, the CPU saves the vector state of the old thread, loads that of
   the new one with its thread pointer, and sets `RSP0`. It closes the ports as in an answer below. It
   loads the root as in [Taking access away](#taking-access-away).
3. It switches stacks.
4. **The last step** is the first thing on the new stack, before anything that can switch again. A thread
   that runs for the first time does it before it looks at its mark. The CPU takes the scheduler lock,
   takes the slot that was left, and drops its claim. It then looks at the whole condition of that
   thread, not only at its state: the wake flag, the mark, and what it waits for. If the thread can run,
   the CPU wakes an idle one. The kernel thread is left out here, because only the boot CPU can run it.
   If the thread has stopped, there is [work for the kernel thread](#work-for-the-kernel-thread).

Until step 4 no CPU can run the old thread, and the reaper cannot free its stack. So a moved thread finds
its complete state, and I7 and S4 hold. A wake that comes between steps 1 and 4 finds the thread claimed,
and step 4 sees it.

### Idle CPUs

A bit mask says which CPUs are idle. With interrupts off, an idle CPU always starts
at step 1. The switch may have made the old thread ready by dropping its claim.
The kernel thread also resumes with interrupts enabled to let the reaper run.

1. It looks for work. If there is some, it leaves.
2. It sets its bit, notes whether the bit was clear, makes a full fence, and looks again. If there is
   work now, it leaves.
3. It halts with `sti; hlt`. When it comes out, it starts at 1 and does not set its bit first.

**Leaving.** A CPU that has set its bit clears it when it leaves, for whatever reason. **If a waker has
taken the bit, it wakes one more idle CPU**, because there can be more work than it takes. That is so if
the bit is clear already, or if the step 2 that found the work saw it clear although this CPU had set it.

**A waker** stores its reason and makes a full fence. Then it reads the mask, chooses a bit, and clears
it in one atomic operation. It nudges that CPU only if this operation changed the bit from 1 to 0, and
otherwise chooses again, until the mask is empty. **A wake of *n* threads takes up to *n* idle CPUs in
this way.** An interrupt handler takes one, because it stores a byte, or a count and then the bit of its
source (ADR 0061), and does not know who waits. If that makes several threads ready, the CPUs that leave
pass the nudge on until one finds nothing. The handler releases its source lock before looking at the
idle mask. The scheduler checks the byte, the count, or the bit as the condition of the wait.

### Work for the kernel thread

Only the boot CPU can do it. **Whoever has such work stores it, makes a full fence, and nudges the boot
CPU if its bit is set.** The bit stays set, because a clear one would mean that a user thread is ready.
The sources are the last step of a switch that left a stopped thread, a process or another object that
goes onto the reaper's list, a device whose reset begins, a turn that is handed to the kernel thread, and
a kernel wake from another CPU, which sets the wake flag. Returning COM1 can
publish console bytes and requests a kernel wake after releasing the receiver. A device that only waits for a tick is no work.

The kernel thread halts in three places. Each follows the steps above with the bit of the boot CPU.

| Place | Looks for |
| --- | --- |
| Idle step | The wake flag, which the look clears in one operation; user threads; the reaper's work |
| Wait for the end of a process, or for the reaper | User threads; the reaper's work |
| Wait for the turn of the file system | Whether it is the owner, a later tick, or user threads |

**A look does not take the kernel lock.** Interrupts are off, and the boot CPU counts the time. Its APIC
keeps one tick meanwhile and loses the next one, so two looks in a row have to end within the 10 ms between
two ticks. The relax function does not help here, because it answers confirmations and not interrupts. With 8
CPUs a look can wait for 7 holds. At 1 ms each, which is about the [longest hold](#the-longest-holds), two
looks could take 14 ms. So the kernel thread looks for the end of a process between two waits, with
interrupts on. Only the reaper can settle a process or drop its last reference, and that is the kernel thread
itself, so nothing is missed. The kernel thread reads the disk-turn owner from an atomic without
taking the kernel lock.

The scheduler takes its lock for the thread choice. The reaper's readiness check reads the
objects-list hints and stopped-thread hint without a lock. The list owners publish and clear
their own hints, and the scheduler publishes an unclaimed stopped slot before the nudge.
See [ADR 0070](0070-detached-channel-queues.md#reaper-readiness).
Reset deadline and device state reads use the registry's publication.
`device_start` still reads every entry of the message table in one `PCI` hold. A device appears
or leaves Running under `OBJECTS`, which also serializes a wait or register mapping with that change.

**The wake flag belongs to the idle step alone.** Every tick and every device interrupt of the boot CPU
sets it, so a wait that looked at it would never halt. The idle step no longer clears it after the halt, which
could wipe out a wake from another CPU.

A single cooperative step serves the console, disk, and confirmation waits.
It returns to the same stack after giving ready user threads a turn. With
interrupts on it advances the reaper and device work. The reaper skips a
process step that could close the last file or directory reference, including
one carried by a queued endpoint. It can take apart wait sets and fault
ports, free stopped thread stacks, withdraw process rights, and settle a
process after its last release. A process with a deferred step goes to the
back of its queue. The disk wait looks again at each tick even when no user
thread is ready.

The reaper may itself have joined the disk queue to finish a release. In that
wait the outer call remains the owner of the reaper, and only device work and
user threads advance. No wait polls the shell or the executor. Device progress
uses neither the console lock nor the disk turn, and the disk owner can finish
without either the shell or the reaper.

### Ending threads on other CPUs

`mark` nudges the CPU that claims the thread. If no CPU claims it, the mark acts as a wake, because the
thread has to run to unwind.

Every return to user mode, after a call, a fault, and every interrupt from ring 3, looks for the mark
**after** it has turned interrupts off, and after the work on [direct ports](#direct-ports). It reads an
atomic copy of the mark. From this look to the return the CPU takes no lock and answers no other CPU. A
mark that comes later finds the nudge pending, and it is taken right after `iretq`. So a thread leaves
user mode within one interrupt, and at its next tick if the nudge is lost. The look at every return is
built with [ADR 0050](0050-exceptions-and-foreign-execution.md#the-x86-64-entry), in
`arch/x86_64/entry.rs`.

A thread in the kernel goes on until it waits or returns, as today. `fault_stop` of [ADR
0050](0050-exceptions-and-foreign-execution.md#stopping-a-running-thread) sets a second bit beside this
copy of the mark. It then asks the CPU that claims the thread, and only that one, for a confirmation, so
it knows that the thread has left user mode.

## Taking access away

This is step 3 of [ADR 0045](0045-memory-objects-and-user-copy.md). It applies to unmap and to a protect
that takes access away. A map needs it only when it is taken back.

**A CPU that loads a root** publishes two, the one that it **has** and the one that it is **loading**:

1. It stores the new root as "loading", with release.
2. It makes a full fence.
3. It loads the root. Its page walker can read entries from here on.
4. It stores the new root as "has", with release.
5. It clears "loading", with release.

**The thread that takes access away** does this:

1. It clears the groups of at most 512 entries, one hold each. Entries change with atomic operations,
   because the page walker of another CPU can set the accessed and dirty bits meanwhile.
2. Each group drops translations on the CPU that changed the entries. After the last group
   the thread reloads its own CR3 if it has the target root loaded and any group ran on
   another CPU. A switch between siblings can retain the same root and its cached
   translations. The thread stays on the same CPU from the reload through the request.
   With no lock held, it closes its own port bitmap and makes a full fence before it
   looks at the other CPUs.
3. For each other CPU it reads "loading" and **then** "has", both with acquire. It records
   a CPU if either field is the target root. Reclaiming kernel-stack leaves in the shared
   kernel half uses `confirm_all` (`Confirmations::ask_all`), which selects every online
   peer CPU with any non-zero `loading` or `has` root, flushes the local TLB first, and
   runs only with no lock held and interrupts enabled (never inside the allocator).
4. If the list has any CPUs, it takes the next number from the global counter with acquire
   and release, raises each listed CPU's **wanted** number, and sends a nudge.
5. It spins with interrupts on until the **done** number of each of these CPUs has reached the new
   number. It answers requests to itself in the loop.
6. Only then does it give new access, release the objects, or remove the mark.

A CPU that is missed loads the root after the fence, so it reads the cleared entries. Read in the other
order, "has" could still show the old root and "loading" nothing any more, while the CPU keeps an old
translation.

One function loads every root after boot. It does nothing if the CPU has the root already, so a CPU never
publishes a root that it does not load. The boot CPU publishes the kernel's root once, before the first address
space exists.

Only a pass that changed entries requests confirmation. A pass requests it once even when
its groups jump across gaps. It uses the target's root, including for an address-space
handle held by a different process. If a later hold finds that the target ended, the
pass still confirms the groups it changed before it gives up.

**The answer.** A CPU reads its wanted number, reloads `CR3`, closes its port bitmap,
and raises its done number with an atomic maximum. Done only grows, so an answer
in the relax function that a nudge interrupts cannot take a later one back.
Requests of several threads merge into one answer.

**A CPU that does not answer** is no reason to stop. The thread keeps waiting and nudges it again at each
of its own ticks. After 1,000 ticks it tries to log one line that names each silent CPU,
and again after another 6,000 ticks. It tries the console lock once per tick while a report
is due. A held lock leaves the line for another tick. A locked writer uses a bounded UART
poll for this diagnostic. Nothing is freed until the answer comes, so waiting is always safe. A test kernel does the same. In debug
builds the wait panics if it starts with interrupts off or with a lock.


Device register and deferred port withdrawal keep a ticket with the PCI
function. Each reset round polls it once and can proceed to other devices and
processes while replies are pending. The explicit last close of a device
still confirms its own port withdrawal. It can clear the pending state even
if the kernel thread has sent a separate request. The reset requires the
ports and register mappings to be withdrawn before issuing any reset step.

A peer with interrupts disabled can confirm as soon as its fixed-size
interrupt-off path finishes, or sooner if it spins on a ticket lock. A grant,
close, or withdrawal still depends on the peer being scheduled. The
[confirmation measurements](#confirmation-measurements) saw up to 911,063
instructions in single-threaded TCG and 5.46 ms in multi-threaded TCG. These
are the largest observations in that fixture.

| Question | Answer |
| --- | --- |
| Batching | One request for each pass over the range. A peer drops all translations. The CPU that changes a group still drops up to 64 single pages. A caller that stayed on the same CPU needs no final local reload. |
| The caller or target ends meanwhile | The changer finishes if only the caller ends. If a hold finds that the target ended, the changer confirms any removal from that pass before returning. Teardown owns the remaining mappings and reserves. The changer keeps a reference to the address space object until the call returns. |
| The change is in the address space of another process | Each group works on its target root and limits, including addresses outside the native window. The request names the same root. |
| Destroying an address space | No request. Its threads have stopped and are unclaimed, and no idle context keeps a program's root. The kernel checks "loading" and then "has" of every CPU before it frees the tables. A root that is still there is a panic that names it. In the same hold the address space leaves the list of live ones, and later holds free the tables. Each hold of a sparse user tree visits at most 2,048 parent slots and frees at most 32 private tables. The root is last, and the final count is checked against the charge. |
| Kernel mappings | They are only added (P3), and a CPU never keeps an entry that is not present. So on x86-64 there is nothing to drop and no fault. The kernel publishes an address only after its entry is written, through a lock or an atomic. |
| PCID | Not used. A CPU that leaves an address space forgets it, which keeps the list of CPUs short. |

### Faults on old translations

A CPU can fault on a translation that is older than the entry: a protect that only gives access sends no
request, and a change can be over before the handler takes its first hold. In that hold the handler looks
at the change, then at the record of the mapping, and then at the entry.

| Record | Entry | What happens |
| --- | --- | --- |
| A change is under way that allows the access | Any | The thread waits for its end, and for that of no later change. Then it repeats the instruction. |
| A change is under way that does not allow it | Any | The fault is real |
| No mapping, or it does not allow the access | Unused, absent, or with no more access than the record | The fault is real |
| It allows the access | Present, and allows it too | The handler drops the translation of this page on its own CPU, and the thread repeats the instruction |
| It allows the access | Absent: the page has no memory yet | The fault is real until a pager exists. Later the thread waits for the page, and the fault is real if the page cannot be supplied. |
| It allows the access | Present, with less access than the record | The fault is real. Copy on write will use this state and copy the page. |
| It allows some access | Unused | Panic, because the page tables are damaged |
| Any | Present, with more access than the record | Panic, for the same reason |

All rows but the first two count only while no change covers the page. A mapping without permissions has no
entry, so an unused one is right there. Registers of a device count like other pages, and their pages are never
executable. "Absent" is a state that only test kernels make today. The drop comes before the repeat because
only Intel's manual promises that a fault removes the old translation. After it, the same access can
fault again on this CPU only if another change came. A thread that moves can meet an old translation on the
next CPU too, once on each. The program sees none of this.

**Only a missing access is compared.** The CPU says in the error code why it faults. The handler takes a fault
only if the program made the access and no bit is set but four: present, write, user, and fetch. Any other bit
ends the program without a look at the tables. The bit for a reserved bit in an entry is one, and those
for protection keys, shadow stacks, and enclaves are others. The record knows nothing about these reasons, so a
comparison could find that the access is allowed, and the program would repeat it for ever. A bit that a later
CPU adds is refused in the same way.

ADR 0059 said "So a later change can hide no fault". That is no longer true, and the sentence is gone.
A thread can read a free address while a sibling maps there, and the read then succeeds. This is a race inside the
program, and one order of the two gives this result.

### Copies of user memory

A program can write to its memory on another CPU while the kernel copies it. The kernel promises this:

- The code reads and writes each byte in one instruction, and it never looks at the memory of the program again.
  What the kernel checks is the copy, which nobody else can change.
- Each aligned word of 8 bytes, and each byte at the ends, is whole. Beyond that a copy is any mix of old and new
  parts.
- **No order inside one copy.** Intel says that the stores of one string instruction "may appear to execute out of
  order or be repeated" for another CPU. So a program must not wait for the last byte of a buffer to learn
  that the rest is there, and a program that writes into a buffer during the call can lose its write. It learns
  from the result of the call that the copy is over. Stores after the instruction come after all of its own.

The kernel's own data does not depend on the order or on a repeat, because the source of a copy to a program
belongs to the kernel and does not change.

The instruction stands alone in an `asm!` block, so the compiler can neither split nor repeat it. The direction
flag is clear in the whole kernel (E2). A loop of atomic loads had one bounds check and one call for each word in
debug, and cost more than twice as much in release. **ARM64** has no such instruction in its base set. It needs
a loop of loads and stores of aligned words, for example over one `&[AtomicU64]` for the range, which gives
the same promise. It also needs the caches to agree before copied code runs (`synchronize_code`).

### Direct ports

The process owns its grants under `OBJECTS`. Each user thread slot has
a copy of the ranges and an atomic hint. Under the scheduler lock a grant
change updates every slot whose full process identity matches the driver.
Thread start holds `OBJECTS` as well. It copies the process's current
ranges and sets the hint before publishing the slot as runnable. The
reaper clears both after the slot has stopped and no CPU claims it.

- **An answer closes all ports** on its CPU without a lock. It moves the TSS bitmap
  offset past the limit and marks the bitmap for renewal. The asking CPU does
  the same. A switch between processes closes any enabled bitmap before user code can run.
  After publishing its root, the switch checks port activity and the incoming
  slot's atomic hint against the full process identity. Its CPU claim prevents
  the slot from being reaped or reused while it reads the hint.
  With no grants or enabled bitmaps, an answer has no bitmap work to record.
  A later grant publishes port activity before asking the peers.
- **The return to user mode renews the bitmap.** With interrupts masked, the CPU
  checks the renewal flag and reads the running slot's range copy under the
  scheduler lock. The running thread keeps its claim through this read, and
  the lookup checks its full process identity. The CPU clears every old range
  recorded in its CPU block, writes the new ranges, and clears the flag. With
  an empty list it leaves the offset past the limit. A request answered while
  waiting for the scheduler lock is covered by the copy read after the wait.
- **`device_ports`** publishes its new range and waits for confirmation outside
  the locks. The next return to user mode installs the grant.
- **`device_stop` and the last `close`** wait for the CPUs that can still use the
  revoked ranges. Stopping removes only the device's ranges from the driver's
  slots and closes the current bitmap in the same object hold. After a driver
  ends or a message drops the last reference, the kernel thread confirms
  withdrawal before reset. The remaining grants come back at the next return to
  user mode.

A request scans `loading` and `has` after the change. The return reads the
range copy after publishing the root, so a CPU missed by that scan reads the
updated ranges. Tests exercise real driver threads on different CPUs and
replay an earlier process generation's hint on a secondary after reusing
the arena place and scheduler slot. Reboot moves the boot CPU's bitmap offset past the limit after
halting its peers and before quieting devices.

The original bitmap handoff ran 40 paired release samples per workload on QEMU 11.1.2.
For switches with no port grants, the median change was -0.02%. With a
port-holding driver parked, it was +0.01%. A separate run with two ready
ring-3 proxies and no grants measured -0.28%. In each run, the middle
half of the measured changes included zero.

### Marks and ends in a hold

The end of a process sets the marks of its threads in the hold that ends it. So a thread that finds no mark in a
hold belongs to a process that has not ended, and a hold that adds something for its caller needs only this one look.
Three functions look. A call has no look of its own for such a hold. Only `memory_create` also looks while it clears
pages, so that a thread that has to stop does not clear the rest:

| Hold | Who looks | What the call does then |
| --- | --- | --- |
| A round | The start of every round, before its first check | It ends, and gives back what it holds |
| Another hold on the caller's own handle table | The one function for these holds, before the call sees the table | It undoes its work as for any refusal. The program never sees the error, because the thread stops first. |
| The hold in which `spawn` makes the child | The function that makes a process. The kernel thread has no mark. | It releases the pages, the address space, and the stack |
| A thread is created or started, by a call or by `spawn` | One of the above, and then the function that creates or starts a thread looks at the state of its process | It gets `NotFound`, and nothing has changed |

Holds without a look only take something away, or finish what has begun: the later holds of a change of a mapping,
the return of a call record, the store of a file's position, wakes, and every release. There is one exception.
`spawn` makes and fills the address space of the child before the hold that makes the process, without a look. No
other thread can reach these objects, and they are given back if that hold refuses. Later holds of a mapping
change still check the target state. **A call may not clean up
through the function for its own handle table**, because a marked thread does not get in.

The mark of the caller says nothing about another process. So a hold that adds something to another process has to look
at the state of that one. What the teardown of that process or its marked thread gives back by itself needs no look: a
message in its queue, or a reply in its call record. The functions that create and start a thread check the target.
`process_install` checks that the target is still created in the same hold that moves or copies
every entry and writes the result. The mapping operations check
their target through the address space state check, including when the kernel loads a program.

A user fault enters the same wait loop and checks the mark before joining a port.
The hold that ends a process removes its reports and makes each port that it
receives on count as closed. A resume checks and consumes the ticket under the
object lock, sets the wake before dropping the lock, and leaves the frame to
its owner. Only that thread loads its two bases on the CPU. See [ADR 0050](0050-exceptions-and-foreign-execution.md#which-lock-covers-what).

### Endpoints in a queue that is released

An endpoint counts as queued until the hold that drops the reference its message owned, not only until
its message leaves the queue. So X5 keeps refusing another endpoint in its queue, at most 32 handles can
be there, and the bound of 63 in X2 stays. One place, the release of a reference, ends the count. It
serves the queues of a closed endpoint of either kind, unread messages, and a reply that a call gives back.
The reference carries a flag that says whether a queue has held it. A reply that a send discards has never been in
a queue, so its endpoints were never counted.

The count of the other side, how many endpoints a queue holds, falls when the queue is detached,
because nothing can be added to that queue any more. The detached queue carries its own
work link, payer and any teardown completion. The driver takes references in depth-first order
from the original backing. See [ADR 0070](0070-detached-channel-queues.md).

## File calls

File calls already use the disk without the kernel lock. What changes is how others wait.

**Two turns replace two locks.** Each open file has a turn, and the file system with its disk has one.
The turn of a file comes before that of the file system.

| Topic | Rule |
| --- | --- |
| Order | First come, first served. A thread that finds a turn taken gets a number under the kernel lock and sleeps. The thread that gives the turn up makes the one with the lowest number its owner in the same hold, and wakes it. So nobody can take it in between. |
| The kernel thread | It joins the disk queue. Between looks it runs user threads, devices, and reaper work that can finish without a disk turn. |
| While a thread has a turn | It sleeps for nothing but the turn of the file system. The owner of that one waits only for the device. It polls, as today, on its own CPU. |
| `read` | It gives up the turn of the file before it waits for an absent output page, and starts again. |
| `open` that changes the volume | It reserves an arena slot and a handle slot before the device work, and fills or returns them at the end. This replaces "nobody else runs" in V4. |
| `mkdir`, `unlink`, `rmdir`, `rename`, `truncate` | Publication and sync share one turn. Preparation for a growing FAT32 truncate yields the disk between parts. A mark after publication leaves the sync to the same owner (V15). |
| A mark | It ends the wait for a turn. A thread that got the turn in the same moment passes it on. |

**One park that a mark does not end.** Cleanup needs the turn of the file system also in a thread that
has to stop: for the last use of a file or directory, and to undo an `open`. A failed changing open returns its reservations under the kernel lock, even
after a mark. If the disk work succeeded first, it closes and syncs the node
before it hands over the disk. A last release uses the cleanup entry into
the turn queue, which ignores marks. Its park ends only at handover. The owner of the turn needs nothing
from the threads that wait, so no circle can form. If marked threads looped instead of sleeping, they
could keep every CPU from the owner. S4, S6, and U9 name this exception.

A new owner that was asleep runs at the latest after one round of a CPU, and all others wait behind it.
`spawn` reads its program by the same rules. `net_send` and the network driver keep a short lock.
The waiters occupy one slot per scheduler thread and one for the kernel thread. The disk owner lives in an
atomic so the kernel thread can check without the kernel lock. Writes keep deferred durability through
`sync` or last close. A successful creating or truncating `open` also keeps its last-close sync.
A refused change can have cleared FAT32's clean flag. The call that has cleared it syncs the
volume before it hands over the disk. The change's error takes precedence if the sync fails too. A set-relative or current-relative seek needs only the file turn.

**Growing a FAT32 file.** The open description keeps its file turn. Each disk
turn validates or searches up to 1,024 FAT entries, stages one cluster of up
to 32 KiB, or publishes the new size. The original chain and size stay visible
through another description until publication. Each prepared cluster is zeroed
and linked to a detached chain. An intervening sync flushes and records its
request to restore the clean flag. The last growth completes that request
after publication or cancellation if no ordinary write intervened. A stop
between turns gives the old size and a detached chain that the checker counts
as lost. The last turn clears any gap in the old last cluster, attaches the
staged chain, publishes
the size, and syncs. A cut in this last turn has the ordinary FAT32 limits,
including a chain longer than the entry says.

A competing mutation through another description invalidates the old chain
cursor. The grower cancels its staged chain and retries from the new size.
No space or a mark before publication cancels staging, freeing one cluster in
each cleanup turn. The cleanup ignores a mark so the thread can unwind without
leaving allocated clusters. If the volume refuses metadata writes, it remains
unclean for the checker and mounts read-only. This is the same refusal as for
a failed write or flush in another FAT32 change.

The ext4 writer already grows by making a hole and clearing at most the old
last block. It can return `More` to finish an earlier shortening first. The
kernel mounts FAT32 and the ext4 behavior is exercised by host tests.

### Remaining single-turn disk operations

These bounds describe the current implementation. Dividing these operations
into shorter turns remains open.

| File operation | Bound in one disk turn |
| --- | --- |
| First ordinary free-space count, and later allocation searches | The first allocation that needs a free count scans all FAT entries. A search for one free cluster can also scan the volume. Both examine up to 268,435,444 clusters. A multi-cluster allocation may make another search for each cluster it takes. |
| Read and overwrite | A program moves up to 1 KiB of data in one call. A cold chain validation and a seek each walk up to 8,388,608 clusters for a 32-bit file size and 512-byte clusters. |
| Write past the end | A seek can leave a gap of nearly 4 GiB to allocate and zero in one turn. |
| Shrink, unlink, truncating open, and rename over a file | A validation or free walk can visit up to 8,388,608 file clusters. Freeing each cluster updates up to two FAT copies. |
| Directory lookup, listing, and long-name creation | One scan visits up to 4,096 slots. One readdir index takes one turn. Long-name alias selection can scan those slots for each of 999 candidates, for up to 4,091,904 slot visits. |
| Path resolution | A path occupies up to 256 bytes and names up to 16 normalized components. A lookup at each component can inspect 4,096 directory slots. |
| Read an executable | The loader reads up to 120 pages, or 480 KiB, in one turn. FAT32 also validates the file chain. |
| Sync | Up to two device flushes and two FAT sector updates to set the clean flag. A sync during staged growth flushes without setting the flag. |

## Console output

A program's `write` holds the console for its bytes. Each call returns after the
last byte, so one thread's calls stay in order. Writes by two CPUs can come in
either order. A line split across several calls can have other output between
those calls. Once a write has copied its input, it can finish after the close
or mark that follows. It finishes before its process settles.

Diagnostics from the reaper, device teardown, and service exit reports go
through a ring of 16 records of up to 320 bytes. Producers format first, take
only the short producer lock, and publish a complete record. The formatter
cuts a longer diagnostic at a UTF-8 boundary and adds `...` and a newline.
A full ring counts one loss for each diagnostic it refuses. The next accepted
record carries the count. The console owner drains at most one ringful before
and after each normal write. The kernel thread also tries to drain the ring
between turns when the console is free. A shell write stays synchronous and dispatches
independent work between attempts to take the console. Once it starts waiting,
new program writers yield until it acquires the console. Existing ticket
holders finish first, so new writes cannot keep the shell out of the queue.

The panic owner claims published records without a lock after stopping its
peers and reports any remaining loss count. A record already claimed by a
writer cannot be claimed again. A sibling's fault line may appear before a
program write whose bytes were already copied. A CPU stopped partway through
sending bytes can leave that record or a program's write partial on the wire,
as with other emergency output.

## Console input

### Serial receiver before secondary scheduling

The boot CPU takes COM1 interrupts. User threads can run on every started CPU. One rank-9 lock
serializes all live receiver transactions, wherever they run. Every holder masks
local interrupts. The interrupt handler takes only the receiver lock and releases
it before waking either executor or scheduler. The receiver holds end after a
bounded drain, a pulse, or a register read. Transmit polling releases the
receiver between polls.

Routing all receiver work to the boot CPU would preserve a single producer. It
would need a mailbox and a reply for a synchronous claim, read, or close. A
caller holds the kernel lock during those operations, so deferring them would
also change when a handoff takes effect. The source lock keeps the current
handoff in its object hold and reuses the lock order used for MSI-X.

1. Claim changes the owner, resets the delivery count and its acknowledgment,
   and clears the wait-set bit in one receiver hold. COM1 delivery increments
   the count and sets the bit in the same lock. A byte waiting at claim raises
   the count and bit for the new owner. The scheduler reads the published count
   and bit without taking the receiver lock.
2. Boot, the COM1 handler, and return publish console bytes under the same
   receiver lock. The ring advances its head for one producer at a time.
3. Line-status reads during output, including a returning kernel breakpoint,
   save errors under the receiver lock. The driver reads status and data and
   takes the saved errors in one hold. Return discards the old driver's saved
   errors. Panic output can poll the UART directly after stopping its peers.
4. Return drains up to 32 bytes and pulses the receive interrupt enable if
   data is still ready. The handler checks ownership, drains, and rearms under
   that same lock. After return publishes bytes, it releases the receiver and
   wakes the kernel executor and one idle scheduler CPU. A blocked reader can
   run without a tick or another receive edge.

The `serial-input` case uses secondary idle stacks for the handoff and output
races. Its last boot stops a CPU that holds the receiver and checks the panic
report. The `udev-negative` case exercises the mediated interface from ring 3.

### Buffered console input

The receiver lock serializes production without taking the input consumer lock (C1).
One reader takes bytes at a time under that lock. The program's claim on the
buffered input uses the object hold and the input consumer lock. The kernel's
shell looks at that claim under the input consumer lock each time it takes a
byte. A blocking `read` that finds no byte, because another thread
took it, waits again and never returns 0 for that.

The lock of the input holds the number of processes with a claim, so no look needs the kernel lock or a walk. A
claim is a value in the process, and its drop lowers the number. A process claims the input when one of its threads
waits in `read`, as before. So the kernel's shell can take a byte before the first wait of a program, unless the
program is the shell's own child.

## Devices

| Topic | Rule |
| --- | --- |
| Device interrupts, messages, COM1 | All go to the boot CPU. Spreading them is later work. It also checks its own controller before a vector is given back, because the kernel thread does the teardown. |
| MSI-X sources | Count, mask flag, and mask word change under the lock of the source, with interrupts off, in the handler and in every call. The [COM1 source](#serial-receiver-before-secondary-scheduling) has its own ownership rules. |
| Drivers of the kernel that poll | The disk runs under the file system's turn. The network device has its lock, and nobody waits for the device under it. |
| I/O APIC, PIC, PIT, CMOS clock | Used at boot, before other CPUs start, and by test cases on the boot CPU. The `PCI` lock guards the ports of configuration space. |

## Panic

One atomic, the panic word, says which CPU stops the machine and why. The first one to set it wins.

1. A CPU that panics turns interrupts off and sets the word. If another CPU was first, it sets its own
   halted flag and halts, because an NMI does not arrive inside an NMI handler. If the word already names
   this CPU as the panic owner, it goes straight to the stop. A panic on the reboot
   owner claims the panic report and follows the panic stop path.
2. The winner changes each "starting" and "entered" to "given up", as the table in
   [Starting the CPUs](#starting-the-cpus) says. Such a CPU cannot report any more, and it halts. Every
   other CPU that is "up" gets an NMI, also one that reported in this moment. It sets its halted flag and
   halts. An NMI without the word is fatal, as today.
3. The winner waits for the flags, up to 100 ms of its own APIC timer, which it sets to one masked shot.
   A bound on consecutive identical timer reads handles a timer that has stopped.
   The winner checks the flags again after the shot before reporting.
4. It writes to the serial port and the screen without any lock, as today. A CPU that has not halted is
   named, and does not stop the report.

A halted CPU can hold any lock, so the panic path takes none. A CPU never exits QEMU while another one
reports. A secondary CPU that panics runs the same stop protocol as the boot CPU.

**Restart.** `reboot` takes the disk turn and holds it through reset. It syncs, sets the
stop word, and uses the same NMI mechanism. It waits for up to 100 shots of 100 ms and
checks the flags after each shot and once more at the end. It retries failed sends
between shots so even the last accepted send gets a shot for acknowledgment. A send
counts once the local APIC clears the command's delivery-pending bit. The reboot owner
names each CPU still outstanding once after about a second and halts if a stop NMI
could never be sent to a CPU still waiting to halt.

If each outstanding stop NMI was sent, the owner continues to device shutdown and reset.
It takes no lock after stopping its peers. The registry publishes which functions have to
be left alone before writing the bit that starts a function-level reset. Reboot uses the
published decisions to turn bus mastering off for the other assigned devices (ADR 0060).
It reads each command register back and retries the write if mastering is still on. The
shell prints the restart message before stopping the peers.

## Memory order

x86-64 keeps stores in order, so missing ordering would show no error there. All shared data outside a
lock therefore uses named orderings from the start, and the table is what ARM64 has to meet.

| Place | Needed |
| --- | --- |
| Claim of a thread | The scheduler lock |
| Copy of a mark | Release when set, before the nudge. Acquire at the return, after interrupts are off. |
| Disk turn owner | Release when the kernel lock stores the next owner. Acquire in the scheduler's cleanup park and the kernel thread's idle look. The next owner can then access the namespace and disk state. |
| Idle mask, and work for the kernel thread | Store the reason, **full fence**, read the mask. On the other side: set the bit, **full fence**, look for the reason. Each change of a bit is one atomic operation with acquire and release that returns the old bit. |
| The two roots | CPU: "loading", **full fence**, load, "has", clear "loading", every store with release. Asking thread: entries, **full fence**, "loading", "has", both with acquire. The check before tables are freed is an asking thread too. |
| Global number | Acquire and release in one operation. So a later number covers the cleared entries of all earlier ones. |
| Wanted and done | Atomic maximum with release, acquire to read. The answer drops translations between them. |
| Entries of page tables | Visible to the walkers before the request is sent. ARM64 needs a barrier also after an entry is made present. |
| Nudge | Its reason is visible before the interrupt is sent. ARM64 needs a barrier before the write to the controller, and so would x2APIC mode. |
| State of a starting CPU | Release when the boot CPU sets "starting" after the row. Acquire and release in each later change. |
| Panic word, halted flags | Acquire and release for the word, release and acquire for a flag |
| Published device state, reset deadline, and reboot decision | The registry stores each with release under `PCI`. Its readers use acquire. The assignment identity and its state share one atomic value. |
| Input ring | As today: release after the byte, acquire before it |
| Count and bit of an interrupt source (ADR 0061) | The handler raises the count and then sets the bit, both with release, before the fence of the row on the idle mask. A round clears the bit in one atomic operation with acquire, and reads the count after it. |
| Device memory | The drivers' fences stay |
| Bytes of user memory | One `rep movsq` for the aligned words, and relaxed atomic loads and stores for the bytes at the two ends. The word of `atomic_wait` (ADR 0061) is read in one load of 4 bytes. See [Copies](#copies-of-user-memory). |
| New code | x86-64 needs nothing more: the answer and `iretq` serialize. ARM64 maintains its caches after the confirmation. |

## The architecture interface

These join the contract of [ADR 0047](0047-kernel-architecture-interface.md).

- The index of the running CPU, right in every context, or 0 before its bring-up.
- Start of the other CPUs with a common entry function, and the comparison of their settings.
- `nudge(cpu)`, and a halt of all others for a panic and a restart.
- Access confirmation returns when every CPU that can use the changed root has discarded its old
  translations. The x86-64 implementation takes the root. Peers reload `CR3` and close their port bitmaps. ARM64 can take a range
  and use broadcast instructions.
- With ADR 0050, `confirm_cpu(cpu)`, which returns when this CPU has been in the kernel since the
  request. It is a nudge and an answer on every architecture, because a broadcast takes no CPU out of
  user mode.
- A drop of the translation of one page on the running CPU.

## Alternatives

| Alternative | Why not |
| --- | --- |
| Hold the lock from entry to exit, as [seL4's big lock](https://arxiv.org/pdf/1609.08372) | seL4 runs its kernel with interrupts off and never waits in it. Axiom's calls sleep on their own stacks and wait for devices. |
| Carry the scheduler lock through the switch and release it on the new stack | It needs no claim, but ADR 0034 rules it out, and the save of 512 bytes would be inside the lock. |
| A CLH or MCS lock, as seL4 has | It scales better, but needs new unsafe code, and 8 CPUs may not show the difference. |
| A run queue for each CPU, as [Zircon](https://fuchsia.googlesource.com/fuchsia/+/HEAD/docs/concepts/kernel/kernel_scheduling.md) | It needs balancing or stealing to be fair. A scan of 32 slots is short. The roadmap names such queues, and the performance gate decides. |
| Stop the kernel if a CPU does not confirm | A busy host can hold back a virtual CPU for seconds, and nothing is wrong then. |

## Consequences

These [invariants](../invariants.md) change with the step that makes them untrue.

| Invariant | New content |
| --- | --- |
| A1 | The index before the task register is loaded |
| A5, A6, I3 | The ranks, and source locks with interrupts off |
| P5, P7, S5 | Active means loaded or being loaded on any CPU (built) |
| F1 to F3, P2, P3 | The start page, the four start tables, and when they are given back |
| I1, I4, I6 | The nudge, the idle mask, the wake flag of the kernel thread, the NMI in a panic |
| I2 | Bring-up of the other CPUs after the final IDT |
| I5, C6 | A panic and a restart halt the others first |
| I7, S2, S4 | The claim and the last step. A mark looks at every return to user mode. |
| C1, C2, D13 | One COM1 receiver transaction, a serial producer for the ring, and wake after a return drain (built) |
| G4 | Confirmation after the last group and without a lock, not in the hold |
| U4 | Ports open only at the return to user mode. The call that closes the last device handle confirms port withdrawal before returning. |
| U7, U8 | Copies of memory that changes, and faults on old translations (built) |
| S6, U9 | The park that a mark does not end (built) |
| X2, X5 | When an endpoint counts as queued (built) |
| U9, O6, S8 | What a marked thread and an ended process still get (built) |
| O7 | What nudges the boot CPU for the reaper |
| S7, S8 | 8 idle contexts. Calls run at the same time. |
| V4, V5, V15, D4, D6 | Turns, reserved slots, the undoing of an `open`, and the single-CPU restart (built) |

**What programs can notice.** Threads of one process run at the same time, so a program that shared
memory without atomics or a lock can now fail where one CPU hid it. Messages and output of different
threads can come in any order that their calls allow. Every documented result stays.

| Accepted text | Change |
| --- | --- |
| ADR 0045, "A change that fits into one hold of the lock needs no mark" | Only if it takes nothing away |
| ADR 0047, "Only a timer IRQ from user mode can enter the scheduler" | Any acknowledged interrupt from user mode can |
| ADR 0059, the later change that can hide no fault, and the note about `gs` | The first is gone. Step 4 of the switch stays as it is until ADR 0050 gives each thread a base for `gs`. |
| ADR 0060, whom a handler interrupts, and the rule for the bitmap | An idle CPU. Ports close with an answer and open at the return to user mode. |

The performance gate measures holds, nudges, and confirmations
before anyone splits the lock.

## Order of work

Every case passes with one CPU after each step, and each step is right without the later ones.

| Step | Content | Main files |
| --- | --- | --- |
| 1 | Ticket locks with ranks, the checker, "this CPU holds it" in the test hooks. `FS` and `BLOCK` get ranks until step 4. The module is built only for x86-64, like most of the kernel. ARM64 gets it with its user mode. | New `synchronization/`, `main.rs`, every file with a lock, `tests/hooks.rs`, `kernel/Cargo.toml`, `tools/check-layout.sh` |
| 2 | Data of each CPU, `str`, the larger GDT, separate emergency stacks, `CR0.WP` and PAT, the claim and its last step, the atomic copy of the mark, idle contexts, the idle mask, work for the kernel thread. One CPU uses them. A new crate `cpu-state` holds the mask, the roots, and the counters, with host tests and the models below. | `arch/x86_64/gdt.rs`, `interrupts.rs`, `user.rs`, `vector.rs`, `scheduler/`, `objects/reaper.rs`, `process/mod.rs`, `syscall/mod.rs`, new `kernel/cpu-state/`, `Cargo.toml`, `kernel/Cargo.toml`, `tools/check-layout.sh`, `docs/ARCHITECTURE.md` |
| 3a | Atomic copies and entries, the two roots and the check before tables are freed, faults on old translations, the longest holds | `memory/`, `arch/x86_64/paging.rs`, `objects/address_space.rs`, `syscall/user_memory.rs`, `scheduler/` |
| 3b | The mark and the state of the process in holds that add something, the mark at every return (built with ADR 0050), queued endpoints, console output after the hold, console input | `process/`, `objects/mod.rs`, `ipc/`, `syscall/`, `console/` |
| 4 | Turns, the park that a mark does not end, reserved slots for `open`, a change and its sync in one turn, `reboot` with the turn | `filesystem/`, `syscall/fs.rs`, `devices/block.rs`, `objects/mod.rs`, `wait.rs`, `reaper.rs`, `scheduler/mod.rs`, `process/loader.rs`, `console/shell.rs`, `kernel/object-arena/` |
| 5a | Published device state and reset deadlines, MADT processors, the five startup frames, bring-up and comparison, nudge, and the halt for panic and reboot. Idle CPUs have their own slot value and run no thread. The harness sets the CPU thread mode. Built. | `kernel/acpi-tables/`, `arch/x86_64/`, `memory/`, `devices/`, `console/shell.rs`, `tools/qemu-env.sh` |
| 5b | Confirmation, the answer in the relax function, the end of a change. A hook loads a test root on another CPU. Built for x86-64 page access, register mappings, and direct ports. | `arch/x86_64/paging.rs`, `arch/x86_64/paging/roots.rs`, `arch/x86_64/gdt.rs`, `arch/x86_64/entry.rs`, `memory/`, `scheduler/`, `objects/address_space.rs`, `objects/device.rs`, `objects/ports.rs`, `devices/registry.rs`, `syscall/device.rs`, `syscall/handles.rs`, `synchronization/`, `kernel/cpu-state/` |
| 6 | The kernel thread now advances work while waiting for the console, disk, or a peer. FAT32 growth gives up the disk between parts, and device withdrawal polls for replies. The [serial receiver conditions](#serial-receiver-before-secondary-scheduling) are implemented. User scheduling runs on all started x86-64 CPUs. The serial suite uses four x86-64 CPUs by default and balances its three CI shards by measured case durations. | `scheduler/`, `console/`, `filesystem/`, `objects/`, `tests/`, `tools/`, `.github/` |
| 7 | The runner switch (`AXIOM_ACCEL=kvm`), `tools/ci.sh kvm`, and the on-demand KVM workflow are built. The run with 100 repeats of each of the five cases passed on AMD and Intel hosts. | `docs/`, `tools/`, `.github/` |

The confirmation and direct-port return path are built. Step 5a needs only 1
and 2, so it can come before 3 and 4. A step with new cases also changes `kernel/Cargo.toml` and
`tools/test-serial.sh`.

| Step | Beside the steps of [ADR 0061](0061-atomic-waits-wait-sets-timers-and-clocks.md#order-of-work) |
| --- | --- |
| 1 | None. It changes single lines in many files, so it goes between two of them. |
| 2 | 3 and 8, which change no kernel code outside tests |
| 5a | 3, 4, 5, and 8. Step 1 there is over by then. Step 2 shares `memory/mod.rs`, 6 and 7 the lists of cases, and 9 `interrupts.rs`. |
| 3a, 3b, 4, 5b, 6, 7 | None. They follow that work. Step 9 there comes later if the interrupt objects do not exist by then. |

**Beside the steps of ADR 0060** nothing here runs. Its steps 2a to 6 share the scheduler, `memory/`,
`interrupts.rs`, `gdt.rs`, `shell.rs`, or `boot/mod.rs`. Its step 7, the driver, meets this work only in
`tools/test-serial.sh`, so there one of the two merges first.

## Open decisions

| Decision | Owner | Deadline |
| --- | --- | --- |
| Run queues for each CPU, a queue lock, page lists in requests | Performance gate | With its measurements |
| Affinity, and whether a wake or a device interrupt takes the CPU from a program | Jobs and quotas | Before the freeze |
| A limit above 8, x2APIC mode, comparison of the MTRRs | First real hardware | Before that support |

## Tests and evidence

**Cases.** Handshakes, hooks, and counts decide each result, never the speed of the host. Test kernels
wait for the start of a CPU without the limit of 1 second, except where a case is about it. "Clock
stopped" means that no CPU has a tick, the boot CPU included, so a lost nudge hangs the case until the
limit of the harness.

| Case | Check | Change that must fail it |
| --- | --- | --- |
| `smp` | Four CPUs report, with four indexes and IDs. Each runs a program. The five frames are free again. | A CPU given the wrong block |
| `smp` | A hook makes a thread change its CPU at every switch. It keeps its XMM and x87 registers, `MXCSR`, and thread pointer. | The claim dropped before the save |
| `smp` | One program spins alone for 100 ticks. Its CPU and its count of switches do not change. | The old thread left out when nobody else is ready |
| `smp` | A hook makes one CPU differ, and holds another one in the start page until it is given up. That one goes on while the next one starts, and it halts. The next one runs with its own index and stack. The five frames stay reserved. | A start page that changes for each CPU, the swap after the first use of a stack, or frames given back in any case |
| `smp` | A thread spins in ring 3 on another CPU without a call while its process is ended, by a sibling, a fault, and a kill. Ticks are off on that CPU. | A mark without a nudge, or an interrupt that does not look |
| `smp` | A hook stops a sibling before the hold that creates a thread, and another one ends the process. The creation is refused, and no thread and no stack slot is taken. In a second run the hook itself puts a new thread into the process after its end. The start by a marked sibling is refused, and the process is gone. | No look at the mark and the state of the process |
| `smp` | A CPU panics while another one holds the console lock and a third one prints. In other runs two panic at once, and one panics while another is starting. One whole report appears. | No halt, a panic path that takes a lock, or a starting CPU that does not look |
| `smp` | A program writes to a file without pause while the shell restarts the machine. The next boot finds the volume clean. | The turn given back after the sync, or the other CPUs not halted |
| `smp-ipc` | Pairs of threads on different CPUs exchange a fixed number of numbered messages and calls, with the clock stopped. | The idle bit set after the look, or no nudge from the last step |
| `smp-ipc` | Receivers are ended, closed, and faulted while senders go on. All counts return to the start. | A thread freed while claimed |
| `smp-ipc` | A hook holds a switch between the save and the last step. The parking thread is woken meanwhile, in other runs marked, or its byte arrives. It runs. Clock stopped. | A last step that looks only at the state |
| `smp-ipc` | A hook wakes a thread directly before the hold of its switch, when nothing else is ready. It goes on with its registers, and its count of switches has not changed. | A park that sets the state in an earlier hold, or a switch from a thread to itself |
| `smp-ipc` | A new thread is marked before its first turn. The thread that ran before it runs again. | The look at the mark before the last step |
| `smp-ipc` | Clock stopped, boot CPU halted. A program ends on another CPU, and its parent returns from `wait`. In other runs a parked thread is marked and stops, and a hook sends a kernel wake directly after the halt has ended. | No nudge of the boot CPU for a stopped thread or the reaper's list, a mark that wakes nobody, or a flag that is cleared after the halt |
| `smp-ipc` | The kernel thread waits for a process while an interrupt has set its wake flag. It halts after each look that finds nothing. | A wait that looks at the wake flag |
| `smp-ipc` | One wake makes three threads ready while three CPUs are idle, and a hook holds the CPUs before they leave. The wake itself has cleared three bits and sent three nudges. Then the threads meet at a barrier in ring 3. | One nudge for all |
| `smp-ipc` | One interrupt count wakes two threads, and both run. In other runs a hook stops a CPU between its look and its bit while the handler takes the bit, and stops the handler between its choice and its change while the CPU leaves. Clock stopped. | A CPU that passes nothing on or hides that its bit was taken, or a waker that nudges for a bit it did not change |
| `smp-ipc` | A hook stops the release of an endpoint between its queue and its references. A sender tries to put an endpoint with a full queue into one of them. It is refused, and the list stays below its bound. All three places have a run. | The count ended when the message leaves the queue |
| `smp-ipc` | Two threads read the console, and one byte arrives. One gets it, and the other still waits. The kernel's shell gets none. | `read` that returns 0, or a shell that looks at the claim once |
| `smp-unmap` | Seven peers read a page under the target root. The boot CPU unmaps and replaces the page with a different frame. Every peer answers, then reads the new frame. An unrelated root receives no request. | A missing request, a missing answer, or a stale translation |
| `smp-unmap` | A hook holds back the answer of the other CPU. The call has not returned, the free frames have not changed, and the mark is on the range. The hook moves the clock on by 1,000 ticks, and a line in the log names the CPU. Then it lets go, and the call returns. | Frames freed or access given before the answer |
| `smp-unmap` | The hook stops a CPU between each two steps of loading a root, while another one unmaps a page of the old or the new root. The number of requests is the expected one. | One root, or a store in the wrong place |
| `udev-negative` | An idle secondary loads the driver's root. It holds a register withdrawal reply while the marked range and reset gate are checked. A driver that ends after the first group still confirms the removed prefix. | A missing confirmation, an early finish, or an early reset |
| `udev-negative` | A secondary answers after a grant, and again while publishing the driver's root as loading. Its next return installs the retained port only. Closing the last device handle also closes the peer bitmap before reset. | A missing request, a stale bitmap bit, or a reset without a reply |
| `smp-unmap` | An unmap across a reservation asks once after both mapped groups. A reservation alone asks nobody. The recipient answers on a tick when nudges are suppressed. Two CPUs removing pages from separate spaces also answer each other while they wait. | A request per group, a request for no changed entry, no timer answer, or no answer in the wait |
| `smp-unmap` after scheduling on multiple CPUs | The unmap of 1,024 pages changes its CPU between two groups. The reader sits on the first CPU. | A request to the CPUs seen at the start |
| `smp-unmap` | The target page loses write access before the reply and gains execute access after it. A change whose target ends between groups still confirms its changed prefix. `delegate-end` exercises a marked caller completing a change on a live target. | New access given before the confirmation or an unconfirmed prefix |
| `smp-unmap` | A thread faults on a page after `protect` from read to write, and to execute. A hook counts one drop of this page, and the thread goes on. A page is mapped between a fault and its first hold. A page that was made absent ends the program and not the kernel. | No drop, a fault taken as real, or a panic for a legal entry |
| `udev-negative` and a later run with user scheduling on secondary CPUs | A driver with two threads calls `device_ports` on one, and the other reads the port at once. A hook takes the range while a switch to the driver is under way, and the port is closed when the reset starts. A driver with two devices loses one and returns to user mode on the same CPU. The port of the other one works, and that of the lost one ends the program. | No request from `device_ports`, an asking CPU that leaves its own ports as they are, ranges read before "loading", or a bitmap that keeps closed ranges open |
| `smp-files` | Two threads write 1,000 numbered lines each through one handle. All are there. | No turn for the file |
| `smp-files` | Three threads and the kernel thread wait for the file system, with the clock stopped. They get it in the order in which they came, while the owner asks again at once. A thread that is marked when it gets the turn passes it on. | A turn that is only set free, or one that is lost |
| `smp-files` | A thread that is not marked is first in line, and more marked threads than CPUs close files behind it. All finish. | Marked threads that loop |
| `smp-files` | `open` with create while other threads take the last slots, and one that is ended during the device work. All counts return, and the volume is clean. A thread that is marked inside `mkdir` leaves a clean volume too. | A slot or a sync left out, or a sync in a turn of its own |
| `smp-files` | The output page of a `read` is absent. Another thread reads the same file meanwhile. | A thread that sleeps with a turn |
| `smp-unmap` | CPU A holds the kernel lock. CPU B spins for it with interrupts off. CPU C waits for B's confirmation, and A releases only when C is done. | A relax function that does not answer |
| `smp-lock` | A wrong order, a park with a lock, and a confirmation under a lock or with interrupts off each panic with the names. | The checker off |
| `smp-lock` | A holds the lock. B asks for it, and C asks only after the relax function has reported B. A releases it and takes it again at once. The order is B, C, A, in each of 1,000 rounds. | A lock without a queue |

The rows for steps 3a to 4 run first on one CPU, where a hook gives up the CPU at the critical point.
Step 2 has built `smp-ipc` for one CPU, where a hook does what another CPU would do. It covers the window
between the save and the last step, the wake directly before the hold, the mark before the first turn, the
wake flag, and a wake at each point of the idle steps. A CPU that never runs stands for the idle one that
gets the nudges. A case of its own, `cpu-data`, checks the registers that the kernel sets itself, a write
to a read-only page, and the three emergency stacks of each CPU, also with an NMI during a double fault.

Step 3a has built `smp-unmap` for one CPU. Hooks change a mapping between a fault and the first hold of its
handler, set the bits of a page walker in the middle of a change, write to memory in the middle of a copy, and
look at the two roots between the steps of a load. Six more boots end with the panics that are named above: an
entry that is writable or executable over a record that is not, a page without a record, a record without its
page, and tables that go while a CPU has their root or loads it. Hooks between two holds of a large release
see that no page is found through the root before the first table goes, that each hold frees its 32 tables or
4,096 frames, and that the promise of the frames stays until the last one. A hook in the function that drops a
translation counts its calls. The emulator drops the translation at the fault itself, as Intel's CPUs do, so
no case fails if only the instruction in that function is missing.

Step 3b has built the case `smp-holds` for one CPU. It has the rows above on a thread that is created or started
beside the end of its process, on the release of an endpoint, and on two threads that read the console, in place of
`smp` and `smp-ipc`. The last step of `spawn` beside the end of the parent is checked too. Hooks mark a thread
or end its process directly before ten kinds of hold, and stop a release between its queue and its references.
They take a byte between the look and the read of a program, and claim the input between two bytes of the
kernel's shell. The longest list of a release is counted, and it reaches 63.

The one-CPU case `smp-files` queues callers and the reaper at file-turn hooks.
It checks shared positions, handover after a mark, reservations in full tables, and a read with a missing
output page. The shell resets with one write completed and one still queued. The host checks the FAT32 image.
The four-CPU boot repeats the shared-file writes and the reboot with a disk write queued.

`cpu-start` boots with one, two, eight, and nine advertised CPUs. It checks the active kernel root,
the distinct idle stack and slot, frame return, and nudges with the secondary timers masked.
It triggers panics on the boot CPU and a secondary CPU, including simultaneous panics. One secondary
panics while the boot CPU holds the console lock and a third CPU waits for it. Another boot reboots
while a secondary CPU owns `PCI`. The host checks the volume after reboot. `cpu-start-late` holds a CPU
on the startup page, then makes it try its row after it was given up. Another CPU reports a different
MXCSR mask and a later CPU starts normally. Another boot panics while a CPU is still starting.
`cpu-start-no-frame` tests the one-CPU fallback through the allocator. The `acpi-tables` host tests
cover both processor entry layouts, bad lengths, repeated and disabled processors, and the full
range of supported xAPIC IDs.

The three cases added 53 seconds in debug and 34 seconds in release on an ARM64 Mac with QEMU 11.1.2.
Those are local wall times, including image builds, on 11 boots per profile. The same release cases
took 69 seconds during shared build activity. The hosted jobs have their own timing. Running the older cases with four CPUs belongs to the later scheduling work.

The scheduling cases use a test-only placement constraint to select the
CPU of a thread before its first turn or after it parks. The production
scheduler chooses from the whole ready table. The fork of `smp-ipc`
with four CPUs masks the participating timers. It exchanges numbered
messages and calls, receives a send in the window between save and
claim release, and waits on the boot CPU for a remote thread to stop.
An additional send takes the three idle bits before any woken CPU
leaves its idle steps. A serial interrupt with two ready readers takes
one idle bit. The first secondary passes the wake to the second and
both readers return while their timers are masked.

The executor gives the reaper and ready user threads a turn between
rounds even when the wake flag is set on each round. The `smp` case
sets that flag from an idle secondary with the boot CPU timer masked
and checks both kinds of work. Another check lets six unplaced
threads finish their waits through secondary timers while the boot
CPU stays in the test.

The `smp-stress` case starts four processes without placement on four
CPUs with QEMU's `-cpu max`. A thread from each process records its CPU
and meets the other three at a barrier in each seeded round. The case
requires that several CPUs ran the threads. It also checks each memory
object received from a neighbor, every shared-file append, and resource
cleanup.

The second boots of `futex`, `timers`, and `udev-set` run their real-clock
programs on four CPUs. These programs cover shared waits on a memory word,
lock contention, wait-set timers, and wait sets on a PCI device and its
interrupt. Each first boot retains its one-CPU checks.

The later `udev-negative` boot starts the driver and a sibling on
separate CPUs. The sibling reads a grant from ring 3. It parks, and a
test holds its next root load while the driver withdraws a range.
The loading CPU replies with interrupts off. The sibling returns
with only the retained port, then faults when it tries the revoked port.

**Models.** No case can show that a full fence is missing, because QEMU's emulation adds its own. The
crate `cpu-state` has three models as host tests, without a dependency. They run every order of the steps.

- **Fences:** the roots and the idle bit on two CPUs whose stores reach memory late. It fails without any
  one fence, if "has" is read before "loading", if "loading" is cleared before "has" is stored, and if
  the idle CPU looks before it sets its bit.
- **Nudges:** two or three idle CPUs, the boot CPU with its own work among them, beside a handler that
  makes two threads ready or two wakers at once. It fails without any one of the rules on taking a bit,
  passing on, and what step 2 sees.

- **Switches:** a thread that parks or stops, beside a CPU that wakes or marks it, another one that takes
  threads, and the reaper, which sleeps until it is told. It fails if the claim is dropped before the save,
  if the last step wakes nobody, looks only at the state, or does not tell the reaper, if a park takes two
  holds, and if the reaper takes a claimed thread.

They run in about 2 seconds together, and a test expects that each wrong variant named here fails. They
check the rules, and only the order of x86-64. The code of the crate has tests of its own. The rest needs
a reader.

**The harness.** `tools/qemu-env.sh` passes `-smp` and `-accel tcg,thread=multi` explicitly for x86-64 by default, or `-accel kvm` when `AXIOM_ACCEL=kvm` is set on an x86-64 Linux host with a usable `/dev/kvm`.
`AXIOM_CPUS` selects the number, four by default. CPU startup and fixtures that
depend on a particular topology set their own. Every `RESULT` line reports the
accelerator (`accel=tcg` or `accel=kvm`), and x86-64 runs report the CPU count
(plus `cpu_thread=multi` under TCG). `AXIOM_CPUS=1 tools/test-serial.sh boot sched threads` covers a
single CPU. The debug and release CI jobs run it in their last shards.

The debug cases run in three shards on GitHub and the release cases in five, with a
budget of 15 minutes for each shard. The release cases had three until the release
profile got one codegen unit, which makes each of its kernel builds longer.
The runner assigns the longest estimated case to the shard with the lowest
total. Each shard runs its cases in table order and keeps all boots of a case
together. The Ubuntu 24.04 jobs use four host vCPUs and multithreaded TCG.
The DHCP renewal and TCP retransmission checks retain their timing.

The local QEMU 11.1.2 runs passed both profiles in three shards each. The wall times include
32 x86-64 cases and one ARM64 case in each shard.

| Shard | Debug | Release |
| --- | ---: | ---: |
| 1 | 467 s | 437 s |
| 2 | 472 s | 428 s |
| 3 | 443 s | 406 s |

Hosted, each of the three parts of a suite takes between 9:37 and 12:26 minutes with this default. The
limit for a part is 15 minutes.

**KVM.** One run of the five cases (`smp`, `smp-ipc`, `smp-unmap`, `smp-files`, `smp-lock`), 100 times each, on an x86-64 Linux host. `tools/ci.sh kvm [REPEATS [CASE...]]` and the on-demand `.github/workflows/kvm.yml` workflow make this run. It passed on 2027-01-01 with 2,900 boots. The entry in
`docs/status.md` names the CPUs, the kernels, the QEMU version, and the command. QEMU's emulation shows a
missing request, but it does not show store reordering or real timing.

### Not checked

- A machine without a hypervisor. The secondary CPU start, nudge, and halt have been exercised in QEMU,
  in emulation and under KVM on AMD and Intel CPUs.
  The eight-CPU test loads user roots on idle stacks to exercise confirmation. A separate
  four-CPU boot moves an actual unmap call between groups and confirms the old CPU.
- Forced contention inside the input critical section. The serial wake
  case checks that two secondary CPUs consume different bytes.
- That the copies and the entries are atomic. A case shows that a copy does not come back to a word and that a
  change keeps the bits of a walker. A torn access, or an order that only ARM64 needs, would not show. The case
  splits a copy in two to write in the middle, so that the program writes inside the instruction is not shown.
- That an entry is filled, taken, and changed in one operation. A plain load and store in `fill` or `take` would
  pass every case, because only the walker acts beside them, and only `change` has a hook.
- AMD's manual could not be opened. That a fault does not have to drop an old translation there is second
  hand, and so are its rules for start-up interrupts.
- That real firmware leaves a free frame below 1 MiB, and that it sets the memory types of all CPUs alike.
  The tested QEMU firmware left a free frame below 1 MiB and supplied the processor entries for the requested CPUs.
- The full suite with the new default on hosted QEMU 8.2.2. A local
  QEMU 8.2.2 run covered `smp`, `smp-ipc`, `smp-stress`, `threads`, `futex`,
  `waitset`, `timers`, and `udev-driver` at their selected topologies.
- The cost of `str` and of a nudge on hardware, and whether QEMU keeps an old permission. The test checks when write access disappears and when executable access appears.

## Sources

- [Intel SDM volume 3A, version 093](https://cdrdv2-public.intel.com/929359/253668-093-sdm-vol-3a.pdf):
  3.4.5.1 for accessed bits in read-only descriptors; 5.10.4.1 for what a page fault drops; 5.10.4.3 and
  5.10.4.4 for entries that are not present, and for optional and delayed invalidation; 5.10.5 for the
  protocol between CPUs; 7.7 for NMIs; 7.14.5 for the emergency stacks; 10.2.4 for `str`; 11.1.2.1 for locked
  updates of page tables; 11.1.3 for code changed by another CPU; 11.2.2 for memory order; 11.2.4 for the
  stores of string instructions; 11.4.4 for the start sequence; 12.8.5 for the way to 64-bit mode, the top
  table below 4 GiB, and the time before the IDT is loaded; 13.6.1 for the command register; 13.8.4 for merged
  interrupts; 13.12.3 for x2APIC; 14.12.4 for the PAT after a reset; 14.11.8 for MTRRs on several CPUs.
- [ACPI 6.5](https://github.com/UEFI/ACPI-Specification-Release/blob/ACPI_6.5/source/05_ACPI_Software_Programming_Model.rst):
  the processor entries of the MADT and their flags for enabled and for online later.
- [An Evaluation of Coarse-Grained Locking for Multicore Microkernels](https://arxiv.org/pdf/1609.08372):
  one lock fits a small kernel on CPUs that share a cache. seL4 keeps a set of CPUs for each page table
  and interrupts them before it deletes one.
- Zircon:
  [scheduling](https://fuchsia.googlesource.com/fuchsia/+/HEAD/docs/concepts/kernel/kernel_scheduling.md)
  and its
  [lock checker](https://fuchsia.googlesource.com/fuchsia/+/HEAD/docs/concepts/kernel/lockdep.md), which
  has lock classes and costs nothing when it is off.
- Redox: the text of
  [kernel merge request 282](https://gitlab.redox-os.org/redox-os/kernel/-/merge_requests/282). A release
  waits for the CPUs that use the address space, and they reload `CR3`.
- QEMU: [`-accel` and `thread`](https://www.qemu.org/docs/master/system/invocation.html), and
  [multi-threaded emulation](https://www.qemu.org/docs/master/devel/multi-thread-tcg.html).
