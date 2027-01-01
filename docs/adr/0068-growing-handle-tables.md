# ADR 0068. Growing handle tables

- Status: accepted
- Date: 2026-12-31

[ADR 0048](0048-jobs-and-quotas.md) assigns backing to the job of the
destination table. The handle format can name 65,536 slots. Its highest
index is 65,535. A handle still carries a 16-bit index and a 16-bit generation.
A slot retires when its generation would wrap.

The kernel and each process can install up to 1,024 slots in four slabs.
A full table uses about 32 KiB on x86-64, including its 20 KiB withdrawal
index. Thirty-two full process tables use about 1.01 MiB of the original
4 MiB kernel heap, with about 32 KiB more for a full kernel table. This cap
leaves heap space for other subsystems. Other allocations can exhaust the
heap before a table reaches the cap. The final admission step of job quota
enforcement removes the temporary cap. The handle format still bounds each
table.

Each table acquires slabs of 256 slots. The directory can move, and the slots
stay at their original addresses. A bitmap in each slab names free slots.
Another bitmap names slabs that have free slots. The table chooses the lowest
free index and counts installed free slots separately from room for growth.
A contiguous vector could move slots, and a free list would select indices
in close order. The bitmaps preserve the existing order with at most four
word checks at each level.

The root ledger reserves the cost of a slab and any additional indexing
before allocation. The first reservation includes a box for the table's
bookkeeping. Object holds pass only the pointer to that box when they take
the table out of the process record. The cost includes a new directory
while the old one is still present. Allocation failure cancels the reservation. Successful
growth returns the price of any replaced directory after its memory is
reusable. Filling, cancelling and closing a slot leave these backing charges
alone. A private native process acquires its initial slab outside
`OBJECTS`, keeps it reserved until publication, and cancels the reservation
if the draft is discarded. The boot table acquires its initial slab at
registration.

The final admission hold can allocate one slab while holding `OBJECTS`.
The destination, its installed free count, and the sources and outputs
are checked in that hold. A non-allocating slot check preserves error
precedence. Growth waits until the round's user buffers are ready. Every
syscall batch fits within one slab. Keeping
the admission in one hold avoids a retry after another CPU changes the
destination or consumes its free slots. The heap lock comes later in
[ADR 0062](0062-several-cpus.md#lock-order). The caller can provision backing
under `MEMORY` without parking. Crossing the first slab also
allocates the withdrawal index. The kernel collects records from at most
256 slots, sorts them in place, and joins equal identities. Later growth
allocates one slab and can expand the directory to at most four entries
under the temporary cap.

Receive, channel creation and install make room for all their handles before
dequeue, publication, source moves or output. A call reserves reply slots
before queuing its request. A file open that can change the volume reserves
its handle and object slots before taking the disk turn. A spawn reserves
its destination handle after validating the image and grants and before
publishing its process. Exhaustion keeps the existing `OutOfMemory`.
Archived programs retain the same handle encoding and validation rules.

A terminating process still withdraws all channel rights in one hold.
Above one slab the table keeps a sorted array of distinct tracked object
identities, with one record per object and up to 1,024 records per table.
A duplicate updates counts found by binary search. Inserting a new identity
or removing its final tracked handle can shift up to 1,023 records. The
reaper visits only occupied records and applies a writer count once per
endpoint, even if the table contains hundreds of copies of that writer.
The reaper marks fault receivers when it takes ownership. After device
withdrawal, it withdraws channel rights and closes wait sets before
notifications begin. Queue
release still follows reader ownership and the disk-turn check precedes
any release that could close a file.

The later cursor steps look at up to 256 slots per scan, including holes
and retired slots. The disk-turn preflight can repeat that scan. Each
close step releases at most one reference. After the last close, the
reaper returns at most one slab per hold. It releases every slab, the
directory and the withdrawal index before settlement, even if someone
retains the exit record. [Kernel invariants](../invariants.md) describe the
ownership rules. [Status](../status.md) records verification.
