# ADR 0067. Root job accounting

- Status: accepted
- Date: 2026-12-31

[ADR 0048](0048-jobs-and-quotas.md) specifies jobs and limits. The first
implementation observes the storage of the existing kernel objects and
execution records while admission still uses the existing checks.

A single root ledger lives in the x86-64 object arena under `OBJECTS`. Every
process and object uses that payer. Charge tokens follow reservations, slots,
live records, and detached backing. The ledger prices live uses of the fixed
pools and boxes from their Rust layouts and the size of the mapped kernel
stack. The arithmetic library includes checked deltas for batches with shared
ancestors. The caller owns the job store, and each committed charge carries one
payer and amount. The kernel has one payer. It acquires backing for draft
processes and roots after releasing the object lock.

A release returns the slot charge when the arena removes the object and frees
or retires the slot. The box charge follows the value through deferred
destruction. The fault record and the thread's use of a stack, scheduler
slot, and saved context end after the scheduler drops the last CPU claim.

[ADR 0068](0068-growing-handle-tables.md) adds handle slab, directory and
withdrawal index backing to the ledger. The destination table keeps the
charge until its backing goes back to the heap.

The memory owner reserves bytes for its promised frames and frame list
before promising frames in the allocator. It commits the reservation at
object insertion.
Private program segments, stacks and start records follow this path. The
file buffer used to read an ELF image belongs to the loader's job from its
allocation through its last use. Boot programs read from files use the root
job. A slice of the boot archive requires no buffer allocation.

ADR 0048 assigns the memory object to its creation job and the page tables
and range storage to the target address space's job. All of these uses
currently have the root payer. Additional handles, mappings, and DMA pins
keep the same object alive. Device registers contribute no data frames.
An address range with no access may still own range records or reference
committed memory. It requires no new page tables.

Each address space reserves its root frame and registry entry before
allocation. The existing table preflight supplies the exact number of
additional frames to reserve before changing the range table. A refused
change cancels any table reservation. The same preparation
charges range-record capacity before it grows, including split records.
The capacity and table charges stay with the target across every hold of
a wide change. The 515-table cap and the existing change groups still
bound this work.

The reaper returns the registration charge when it removes the registry
entry. It returns the table and object frame charges in the existing release
groups, after freeing each group. The accounting update takes a short
object hold after the memory hold ends. The range-record capacity and
frame-list charges end when their allocations are returned to the heap.
A frame the allocator refuses remains charged. A token explicitly abandons
unreclaimable backing. Debug builds panic when an outstanding token goes
out of scope without being settled or abandoned.

Taking a heap-wide measurement would cover shared allocator space but would
lose the identity and lifetime of an individual object. Scanning on each
allocation would also lengthen the object lock holds. Keep the production
ledger incremental. At controlled points, rebuild its total independently
from live records and arena reservations and check it against the ledger.
The recount compares page-object frames and draft promises with the frame
allocator and walks registered page trees to check their cached table counts. The
physical sum closes with five named kernel uses: heap pages, kernel and
secondary idle stack pages, kernel page tables allocated since boot,
startup frames still reserved for secondary CPUs, and kernel DMA pages.
Firmware and bootloader pages outside the allocator's usable runs are
outside this sum. The tests also count occupied scheduler and stack slots.
Thread state determines whether a fault record should exist. The root test
checks a detached registration before its release and compares heap usage
after teardown with its baseline.

[Kernel invariants](../invariants.md#root-job-accounting) lists the storage
this implementation observes. [Status](../status.md) records verification.
