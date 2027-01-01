# 0069. Kernel heap backing

Accepted. Implements capped growth for the kernel heap described in
[ADR 0048](0048-jobs-and-quotas.md). Applies to x86-64.

The kernel starts with 4 MiB. It extends the same virtual range in 256 KiB
extents, from independent physical frames. The cap is one eighth of usable
RAM rounded down to the extent size, with a 4 MiB boot floor and a 32 MiB
ceiling. A 256 MiB QEMU guest with 61,040 usable frames has a 29.75 MiB cap.
The physical ceiling of 8 GiB bounds the combined frame lists at 16 MiB.
The 32 MiB ceiling leaves space above those lists and the existing heap users.

## Provisioning

Allocation owners try existing backing first. On shortage, they acquire
capacity before publishing an object, moving a handle, or starting a range
change. The global allocator takes only its own lock. It continues to use
`linked_list_allocator` 0.10.6 and returns null on shortage. The library's
`Heap::extend` can add a contiguous tail without an allocator dependency on
memory or job code. Physically contiguous spans or a separate allocator over
physical aliases would need an allocation strategy for large, contiguous
virtual buffers when the RAM frames are scattered.

Boot prepares the parent tables for the full heap window. The largest heap
window uses 16 leaf tables, or 64 KiB, within the shared kernel mapping.
Under `MEMORY`, a growth takes up to 64 frames into its staging array. If any
frame is unavailable, every acquired frame returns to the allocator before
any leaf is installed. Once all 64 are present, the kernel installs the leaves
and extends the allocator while still holding `MEMORY`. The heap lock follows
`MEMORY` in rank. A range operation that already holds `MEMORY` provides its
own growth callback and preserves its prepared page-table allowance.

After a refusal, the requester uses the size of its allocation to bound
the number of extent attempts. The bound includes one retry per possible
peer CPU. Before growing, it checks that the cap can fit the request and
the live heap bytes. A requester that sees another CPU extend the heap
retries its allocation against that backing first. Range-table allocation
uses the same bound while it holds `MEMORY`, including when another CPU
allocates from a new extent before its retry. Each extent leaves the table
frame budget intact.

RAMFS invokes its allocation policy at each fallible buffer reservation.
Writes reserve all new blocks and their index before changing file data or
size. Creation and rename reserve directory space before editing entries.
The kernel retries the allocation, then the filesystem applies its change
once. Mounted FAT32 reserves its cache and pin array at mount. Its runtime
file operations use that storage and fixed buffers. The heap allocations in
the FAT32 consistency checker serve tests and host tools.

`Backing` under `MEMORY` records each extent once as root-owned physical
backing. `recount_frames` compares it with the page tables and allocator
size. The object arena's job totals price logical allocations inside that
backing. The physical count is excluded from those totals to keep one count
per unit of ownership.

## Reserve and retention

The last 1,024 unpromised frames stay outside heap growth and object promises.
Of these, ordinary page-table work can use 764, covering a full native
address space (515 tables) above the emergency reserve. The last 260 cover the
full 256-page DMA window and up to three parents, rounded up by one frame. The
kernel prepares the DMA parents at boot. Wide address spaces have no fixed
515-table cap; grantable frames and the job ledger limit them, and promised
table frames are excluded from `available()` before range-table heap growth
runs. The previous system-wide object-frame cap is removed.

The kernel prepays the frame-return bitmap at boot (at most 256 KiB) and the
run records (16 bytes per record of allocated capacity). Those heap blocks
stay owned by the frame allocator. It also prepares the 39 guarded ring-0
stacks (624 KiB), the device registries, and the state cleanup uses. Process
exit, the reaper, device reset and the return of backing allocate zero heap
bytes. Ordinary allocations cannot acquire any of this live storage.

The allocator can reuse every freed block. The kernel retains installed
extents up to the cap. Returning an extent would require an allocator that
can detach free spans, withholds them from reuse during a confirmation, and
waits for each online CPU, up to eight. The existing confirmation targets one
user root, and `Heap::extend` has no inverse. The cap bounds the physical cost
of retaining empty space. The kernel keeps its shared paging entries add-only.

Until job quotas are enforced, one process can account for nearly 16 MiB
of live frame lists on an 8 GiB machine. It can fragment or fill the shared
heap and leave other processes unable to allocate even after it releases
large blocks. The resulting high-water mark stays mapped. Job quotas end
the period of shared-cap admission without per-job enforcement and bound
the memory each job can charge. Retained heap pages follow the same extent
policy under quotas.

See [A4–A6, F6, G2, J and P4](../invariants.md) for the allocation and mapping
rules and [the status log](../status.md) for verification.
