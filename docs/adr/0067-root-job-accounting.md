# ADR 0067. Root job accounting

- Status: accepted
- Date: 2026-12-31

[ADR 0048](0048-jobs-and-quotas.md) specifies jobs and limits. The first
implementation observes the storage of the existing kernel objects and
execution records while admission still uses the existing checks.

The x86-64 object arena holds the inline root job and up to depth-8 child
`Object::Job` records under `OBJECTS` (root charges take a direct depth-1 fast
path). Charge tokens carry their payer `JobId` and follow reservations, slots,
live records, and detached backing. The ledger prices live uses of pools
and boxes from their Rust layouts and the mapped kernel stack size.
The arithmetic library includes checked deltas for batches with shared
ancestors. Each child job charges its arena slot, boxed record, and 32-byte
`IpcNode` to its parent, stays alive while any ordinary ledger charge, child job, or process
remains, and cascades empty ancestors upward iteratively when released. The
kernel has one root payer for shared buckets and acquires backing for draft
processes and roots after releasing the object lock.

The kernel reserves the full layout of an arena slab in its own root job
bucket before allocating it. Installing the slab commits that charge.
Vacant and retired slots stay charged to the kernel. A reservation
moves one slot's charge to the intended owner as reserved memory, and
publication commits it. Cancellation or last release returns the charge
to the kernel bucket. With root-only user placement both payers are root.
The total counts each slot once, including while a draft holds it.

The box charge follows the value through deferred destruction. The fault
record and the thread's use of a stack, scheduler slot, and saved context
end after the scheduler drops the last CPU claim. A process starts with one
16-member thread and call-cleanup chunk prepaid in its control record and
allocates further 16-member chunks on demand up to 256 threads, charging each
growth chunk to the process job and refunding growth chunks when the process is
gone.

Scheduler slots live in nonmoving 16-slot heap slabs (one slab installed at
boot, growing up to 64 slabs for the 1,024-slot cap). The kernel reserves a slab's
full layout in the root job under `OBJECTS`, initializes it in place on the
heap outside `SCHEDULER`, publishes it under `SCHEDULER`, and commits the
charge to a vacant scheduler bucket. Creating a thread moves one slot's
charge from the vacant bucket to the thread; cancelling or forgetting the
thread returns that charge to the vacant bucket. A slab is only added when
every installed slot is taken, so a creation that fails later keeps the
installed slab in the same state as a creation followed by an end. A failed or
racing slab growth frees the unused slab outside `SCHEDULER` and cancels its
reservation. The recount checks installed slabs, allocated slots, vacant
scheduler bytes, and live user slots.

The arena starts with 1,024 slots and can install eight slabs of 256
slots, up to 2,048. Lookups select a slab and offset using the existing
16-bit place. Each slab is a fixed-size box filled while staged. An
installed directory entry points to all 256 slots. A two-level free
bitmap selects the lowest available place. A slab remains installed to
preserve generations and retirement. Its directory and bitmaps are part of the static arena.

The heap also serves handle tables, boxed objects, queues and
other subsystems. Each x86-64 arena slot uses 128 bytes, for 262,144
bytes across eight slabs. A 1,024-slot handle table uses 33,112 bytes
including its directory, bookkeeping and 20,480-byte withdrawal index.
Thirty-two full process tables and a kernel table use 1,092,696 bytes.
Thirty-three initial tables for overlapping drafts would add 107,184
bytes. A replacement handle directory can temporarily add 112 bytes.
The fixed arena, live tables and draft tables thus use about 1.38 MiB
together.

For a conservative box estimate, 2,048 records of 440 bytes would add
901,120 bytes. This prices every arena entry as a process record,
which is larger than a thread or wait-set record. Up to 1,024 live
thread fault records add up to 270,336 bytes. Doubling the cap would add
1,146,880 bytes to the arena and box estimate. Queue payloads, per-entry
wait-set storage, other kernel data and fragmentation can still cause
`OutOfMemory` before either the arena or the handle table reaches its
slot limit.

An admission check can account for room in a future slab without
allocating it. Growth after user buffers are ready stages a slab and
cancels its reservation if the rest of slot preparation fails. When a
pair of objects is needed in one hold, both places are reserved before
either is published. The heap follows `OBJECTS` in the lock order.
The kernel keeps live-object counts by kind, so diagnostics do not
walk the arena. Tests can walk the slots to check the ledger and
registrations. The last-close dependency walk follows process links.

[ADR 0068](0068-growing-handle-tables.md) adds handle slab, directory and
withdrawal index backing to the ledger. The destination table keeps the
charge until its backing goes back to the heap.

[ADR 0070](0070-detached-channel-queues.md) charges the channel's fixed
queue backing, including its release record, to the channel creator's job.
Detaching the queue keeps the charge with its backing. The controlled queue fixture
recounts the actual backing before and between reference releases.
[ADR 0072](0072-ipc-root-accounting.md) adds the root atomic counter for native
payloads and call records. Non-root jobs add a lock-free `Arc<IpcNode>` chain
updated per level by `fetch_add`/`fetch_sub` without taking `OBJECTS` and freed
iteratively on drop. A concurrent `job_info` read can transiently see a child's
IPC usage above its parent's while a charge or refund walks ancestors.
A payload in flight inside one system call may briefly outlive its job.
Its node chain keeps the ancestor counters correct and retains up to 1,792
bytes of uncharged node memory across CPUs (J1).

Each wait set reserves and commits its boxed record together with the full
exact capacity of its slot and timer arrays at creation. Adding, changing,
or removing entries adds no charge. Closing the last handle leaves the set
on the closed queue with its full charge intact across every take-apart
step. The charge returns only after deallocation returns the box and arrays
to the heap.

Each device pin reserves and commits its pinned bytes to the requesting
process's job when `device_pin` retains the memory object. Duplicate or
overlapping pins charge their pinned bytes each time without duplicating
the memory object's frame charge. The pin table sits inline in the
boot-allocated PCI registry entry, so pinning adds no heap allocation.
Detached device work keeps its pinned charge and memory reference across
stop, last-handle close, driver exit, and unconfirmed resets. A stuck pin
stays charged until a later confirmed reset and fence let `release_pin`
remove the pin and refund its pinned bytes in the same object hold.

The memory owner reserves bytes for its promised frames and frame list
before promising frames in the allocator. It commits the reservation at
object insertion.
Private program segments, stacks and start records follow this path. Kernel stacks of
user threads are mapped on demand (4 pages each, with an unmapped guard page) and charged
to the creating job. When a thread ends after its leaving CPU claim drops, its stack
charge moves at once to the kernel's `stack_cache` bucket so the ended job gets its bytes
back immediately. Up to 15 free stacks remain mapped for reuse, and the 16th starts a
batch that gives 8 back. Giving stacks back refunds `stack_cache` after `confirm_all`
and frame free. The
file buffer used to read an ELF image belongs to the loader's job from its
allocation through its last use. Boot programs read from files use the root
job. A slice of the boot archive requires no buffer allocation.

ADR 0048 assigns the memory object to its creation job and the page tables
and range storage to the target address space's job. User programs currently
run in root. Kernel tests exercise child payers. Additional handles, mappings, and DMA pins
keep the same object alive. Device registers contribute no data frames.
An address range with no access may still own range records or reference
committed memory. It requires no new page tables.

The root registry starts with 32 heap-allocated slots and grows by doubling
up to a temporary cap of 128 slots. Growth reserves the full replacement
table in the root job, allocates it outside `MEMORY`, copies existing entries
to their original indices under `MEMORY` so every registered root keeps its
stable place and active CPU claims, publishes the new table in one step, drops
the replaced table outside `MEMORY`, and commits the new charge while
refunding the replaced one only after the heap has it back. A racing growth
drops its unused table and cancels its reservation. A failed growth leaves no
charge or table change behind. System calls, page faults, context switches,
and mapping changes resolve roots directly by stable place without scanning
the registry. Each address space reserves its root page-table frame before
allocation. The existing table preflight supplies the exact number of
additional frames to reserve before changing the range table. A refused
change cancels any table reservation. The same preparation charges
range-record backing before it grows, in doubling steps up to a temporary cap
of 1,024 ranges per space, reserving the replacement allocation before growth
and returning the replaced backing charge after the heap can reuse it. Whole-range
and whole-window unmaps allocate no heap memory even at a full table.
The capacity and table charges stay with the target across every hold of
a wide change. Exact preflight counts missing page tables in bounded holds
without marking a range, promises their frames and charge before marking,
and installs large counts in bounded groups of 32 tables while committing
each group's charge inside the same object hold. If the target ends or a
concurrent change installs a shared parent between groups, the remaining
frame promise and charge reservation are cancelled cleanly. The 515-table
per-space cap is removed; grantable frames and the root ledger bound table
growth.

The reaper returns the table and object frame charges in the existing release
groups, after freeing each group. The accounting update takes a short
object hold after the memory hold ends. The range-record capacity and
frame-list charges end when their allocations are returned to the heap.
The root registry retains its installed table backing up to the cap and keeps
that exact charge in the root ledger, checked by the recount.
A frame the allocator refuses remains charged. A token explicitly abandons
unreclaimable backing. Debug builds panic when an outstanding token goes
out of scope without being settled or abandoned.

Taking a heap-wide measurement would cover shared allocator space but would
lose the identity and lifetime of an individual object. Scanning on each
allocation would also lengthen the object lock holds. Keep the production
ledger incremental. At controlled points, rebuild its total independently
from live records, closed wait sets, device pins, detached device work,
and arena reservations and check both memory and pinned totals against the
ledger. Under `OBJECTS` and then `PCI`, the recount checks every live and
closed wait set's array capacity, verifies the closed wait-set queue, walks
each PCI entry's pins and detached stopping or withdrawal state, and checks
every pin's live memory object and charge token.
The recount compares page-object frames and draft promises with the frame
allocator and walks registered page trees to check their cached table counts. The
physical sum closes with five named kernel uses: heap pages, kernel and
secondary idle stack pages, kernel page tables allocated since boot,
startup frames still reserved for secondary CPUs, and kernel DMA pages.
[ADR 0069](0069-kernel-heap-backing.md) defines the root's heap backing
charge and how the recount checks it against the mappings.
Firmware and bootloader pages outside the allocator's usable runs are
outside this sum. The tests also count occupied scheduler and stack slots.
Thread state determines whether a fault record should exist. The root test
checks a detached registration before its release and compares heap usage
after teardown with its baseline.

[Kernel invariants](../invariants.md#root-job-accounting) lists the storage
this implementation observes. [Status](../status.md) records verification.
