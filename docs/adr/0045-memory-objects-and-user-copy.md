# ADR 0045: Memory objects, mappings, and user copy

- Status: accepted
- Date: 2026-12-28

## Decision and scope

Memory becomes a kernel object that exists apart from the places it is
mapped. A program creates an object, maps it, changes the permissions of a
mapping, and unmaps it. A system call that reads or writes user memory takes
effect only when every page it needs is present. It checks, copies, and
changes kernel state in one hold of the kernel lock, and it holds no page while
it waits.

| Part | Built by |
| --- | --- |
| Anonymous objects, map, unmap, protect, reserve, query, the user heap, and the copy rules | Memory objects and mappings, Mechanisms stage |
| Changes to a mapping on several CPUs | SMP, Mechanisms stage |
| Device memory and its cache modes | Device access from user space, Mechanisms stage |
| Policy for executable memory | Jobs and quotas, Service boundary stage |
| Removal of mappings on revocation | Revocation domains, Service boundary stage |
| Copy-on-write children and pagers | Copy-on-write and file-backed paging, Service boundary stage |
| Swap | Memory pressure and swap, Linux and Server stage |

This record fixes the present rules and the room the later parts need.
[ADR 0044](0044-kernel-abi-version-and-entry-library.md) defines `Handle`,
"no effect", and the rules for records.

## Terms

| Term | Meaning |
| --- | --- |
| Memory object | A fixed number of pages, with a kind and a cache mode |
| Mapping | A range of one address space that shows a range of one object |
| Committed page | A page whose memory the kernel has promised and accounted for |
| Absent page | A page with no frame that can serve the access now. Its content is with a pager or in swap, or it is a copy-on-write page that must be copied before a write. A committed page can be absent. |
| Pager | A user-space service that supplies page content |
| Kernel lock | The one lock that protects kernel state. Until the kernel uses several CPUs, a stretch of kernel code that does not give up the CPU takes its place. |

## Memory objects

An object has a size in whole pages, fixed when it is created. New pages read
as zero. The object holds a reference to each of its frames, and a frame is
freed when its last reference goes. A copy-on-write child therefore survives
its parent. Handles and mappings keep an object alive. Closing or sending away
a handle does not remove a mapping.

| Kind | Value | State |
| --- | --- | --- |
| Anonymous | 1 | Built first. Creation commits every page or fails. |
| Copy-on-write child | 2 | Reserved |
| Pager-backed | 3 | Reserved |
| Device memory | 4 | Built. `device_memory` of [ADR 0060](0060-device-access-from-user-space.md) makes it, for the driver of a device. |
| Entry library | 5 | Only the kernel maps it, see ADR 0044. No handle to it exists. |

| Cache mode | Value | State |
| --- | --- | --- |
| Normal, write-back | 0 | Built first |
| Uncached | 1 | Built, for device memory only |
| Write-combining | 2 | Reserved for device memory |

The cache mode belongs to the object, so two mappings of one page never
disagree.

| Right | Allows |
| --- | --- |
| `READ` | A readable mapping, and `memory_info` |
| `WRITE` | A writable mapping |
| `EXECUTE`, new, bit 4 | An executable mapping |
| `DUPLICATE` | Another handle with the same or fewer rights |
| `TRANSFER`, new, bit 5 | Sending the handle away, see [ADR 0046](0046-handles-and-messages.md) |

`memory_create` accepts any subset of these five. Another right returns
`InvalidArgument`. A 1.0 program cannot name `EXECUTE` or `TRANSFER` in any call.
It gets `InvalidArgument`, as today.

Until the shared memory work, no memory object leaves its process. The old
`send` and `spawn` refuse the kind with `Unsupported`. The same release that
lifts this makes every path into another process check `TRANSFER`, so a creator
that left the right out can rely on it from the first day.

**Executable memory.** Any program may ask for `EXECUTE` in `memory_create`, or in
`memory_create_in` of ADR 0048, which charges another job. The policy of its own job
decides, and refuses by default with `AccessDenied`. A launcher allows it for a program
that needs it. The policy arrives before the candidate. Until then no program is
refused. It applies where the right is created. Afterward the handle carries the
permission, as with every other right. Two views of one object, one to write and one to
execute, need a handle with both rights, so they need the same permission.

**Pages that depend on a pager.** `memory_info` sets a flag if any page of the
object may have to come from a pager. The flag is fixed at creation, and a
copy-on-write child inherits it. A service that must not wait for a client's
pager refuses such an object.

## Address spaces

An address space holds the mappings of a process. Each address in it is
free, reserved, or mapped. A reserved range has no memory, faults on access,
and is never chosen by the kernel for something else. The kernel never merges
adjacent ranges.

`address_space_self` returns a handle to the caller's own address space with `READ`
and `WRITE`. It has neither `DUPLICATE` nor `TRANSFER`, so it stays in the process.
The mapping calls can act on a handle to another address space, such as the one
`process_create` returns for a native or foreign child. An ended space keeps its limits after its root and mappings are gone
([ADR 0063](0063-delegated-process-control.md)).

A mapping records its permissions now and the maximum it can ever have.
The maximum cannot exceed the rights of the object handle used to map it. The
mapping also carries every revocation guard of that handle and of the address
space handle. Splitting it or changing its permissions keeps them.

The only permission sets are none, read, read and write, and read and
execute. The loader maps program segments and stacks as objects of their own.
The maximum of each such mapping equals its first permissions, so a program
cannot write its loaded code or execute its loaded data.

### Calls

Arguments are in order. The result is in `value`. A call checks the whole range
and reserves all bookkeeping before the first change, so a refused call has no
effect.

| Call | Arguments | Right | Result |
| --- | --- | --- | --- |
| `memory_create` | size `u64`, rights `u32`, flags `u32`, which is 0 | None | Handle |
| `memory_info` | object, pointer to `MemoryInfo` | `READ` | 0 |
| `address_space_self` | None | None | Handle |
| `address_space_info` | space, pointer to `AddressSpaceInfo` | `READ` | 0 |
| `address_space_map` | space, pointer to `MapRequest` | `WRITE`, and the object rights for the maximum | Address |
| `address_space_reserve` | space, address or 0, length | `WRITE` | Address |
| `address_space_protect` | space, address, length, permissions `u32` | `WRITE` | 0 |
| `address_space_unmap` | space, address, length, flags `u32` | `WRITE` | 0 |
| `address_space_query` | space, address, pointer to `RegionInfo` | `READ` | 0 |

Sizes, lengths, offsets, and addresses are in bytes and `u64`. They are
multiples of the page size, except the address of a query. A range holds its
start and not its end.

`MapRequest`, 48 bytes:

| Offset | Field | Size | Meaning |
| --- | --- | --- | --- |
| 0 | object | `Handle` | Memory object |
| 8 | offset | `u64` | Start in the object |
| 16 | length | `u64` | Bytes to map |
| 24 | address | `u64` | Fixed address, or 0 for the kernel to choose |
| 32 | permissions | `u32` | Read 1, write 2, execute 4 |
| 36 | maximum | `u32` | Highest permissions `protect` can set. Write and execute can both be present here. |
| 40 | flags | `u32` | 1 maps inside reserved ranges and needs a fixed address. Other bits are zero. |
| 44 | reserved | `u32` | 0 |

`RegionInfo`, 48 bytes, describes the whole range around any address:

| Offset | Field | Size |
| --- | --- | --- |
| 0 | start | `u64` |
| 8 | length | `u64` |
| 16 | offset in the object | `u64` |
| 24 | state: 1 free, 2 reserved, 3 mapped | `u32` |
| 28 | permissions | `u32` |
| 32 | maximum | `u32` |
| 36 | kind | `u32` |
| 40 | cache mode | `u32` |
| 44 | reserved | `u32` |

For a free or reserved range, the object offset and every field after the state
are 0.

| Record | Size | Fields in order |
| --- | --- | --- |
| `AddressSpaceInfo` | 32 | lowest address `u64`, end address `u64`, mapped bytes `u64`, page size `u32`, reserved `u32` |
| `MemoryInfo` | 32 | size `u64`, committed bytes `u64`, kind `u32`, cache mode `u32`, flags `u32`, reserved `u32`. Flag 1 means a page may depend on a pager. |

Protect can cover part of a mapping, or several mappings. Unmap can cover any mix
of mapped and reserved pages. Without a flag the whole range is free afterward.
With flag 1 the whole range is one reservation afterward, whatever it was before.
A map with flag 1 can cover several reservations if every page of the range is
reserved.

If several rows apply, the call returns the first.

| Failure | Result |
| --- | --- |
| A handle argument is stale, dead, has the wrong kind, or lacks the right | `InvalidHandle`, `Revoked`, `WrongKind`, `AccessDenied` |
| Zero length, a value that is not a multiple of the page size, overflow, or a range outside the address space | `InvalidArgument` |
| An unknown permission, right, or flag, a nonzero reserved field, or a bad pointer | `InvalidArgument` |
| Flag 1 in a map without a fixed address | `InvalidArgument` |
| Write or execute without read, in `permissions` or `maximum`, or write with execute in `permissions` | `InvalidArgument` |
| `permissions` above `maximum` in a map | `AccessDenied` |
| The object handle in `MapRequest` is stale, dead, has the wrong kind, or lacks a right that `maximum` needs | `InvalidHandle`, `Revoked`, `WrongKind`, `AccessDenied` |
| `EXECUTE` refused by the job policy | `AccessDenied` |
| A range outside the object, or an object that a [resident](#pagers-stay-resident) address space cannot map | `InvalidArgument` |
| The process of the address space has ended ([ADR 0063](0063-delegated-process-control.md)) | `NotFound` |
| Any change to the entry library's mapping | `AccessDenied` |
| A fixed address that touches a mapping, or touches a reserved range without flag 1 | `AlreadyExists` |
| Flag 1 in a map with a range that is not wholly reserved | `NotFound` |
| Unmap with a free page in the range, or protect with a page that is not mapped | `NotFound` |
| Protect above the maximum of a mapping | `AccessDenied` |
| Protect that adds write to a mapping that a resident address space cannot write | `InvalidArgument` |
| No room in a job for a charge | `QuotaExceeded` |
| No frames, no free range of that length, no handle slot, or no room for the bookkeeping | `OutOfMemory` |

Every call that takes a pointer can also return the results under
[user copy](#user-copy). Quotas add their own error when jobs exist. Until then
the kernel limits an address space to 256 ranges and 515 private page-table
frames, including the root. A map or protect that would need more page-table
frames returns `OutOfMemory` before changing the range. Tables stay until
teardown, including when unmap removes the last page of a table. The kernel
also keeps a reserve of frames that no object can take. These numbers are
kernel limits and may change without changing the ABI.

### Changing a mapping

These rules cover map, protect, and unmap. They hold on several CPUs, where a
CPU can keep using an old translation after the page table changed. They also hold
for a range so large that its page-table writes need several holds of the lock.

1. **Prepare.** In one hold of the lock, the kernel checks the whole range and
   reserves everything the change needs, such as the records for a split range and
   the memory for page tables. Then it marks the range as changing. A failure up
   to here has no effect. After it, no other call can take these reserves.
2. **Take away.** The kernel removes the access that goes away from the page table.
   For every other call it is gone since the mark was set.
3. **Wait for every CPU.** The kernel releases the lock and waits until no CPU can
   use the old translation.
4. **Give.** The kernel does the cache maintenance, writes the new page-table
   entries, and frees the frames that lost their last reference. After the last of
   these writes it removes the mark. Only now is the range free, reserved, or
   mapped with its new permissions for other calls.

A change that takes no access away skips steps 2 and 3. That is the only
shortcut. A change that fits into one hold of the lock needs no mark.

While a range is marked, a map, reserve, protect, unmap, or query of it waits at
the target address space without the lock. A fault or a call buffer in that range
waits there too. A mapping with a revoked guard
counts as an unmap that is not finished, except that a call buffer in it is refused and
a thread that faults in it gets the fault, see [ADR 0049](0049-revocation-domains.md).
The kernel never picks an address in it. The hardware does not know the mark, so another
thread can already use pages that a map has written, and pages that an unmap has not
reached yet. A fault waits only if the permissions after the change allow the access.
Otherwise it is real at once. [ADR 0059](0059-threads-thread-local-storage-and-vector-state.md)
says how a thread waits after a fault.

The address space owns the reserves and mappings of a change. The changer holds one
reference to the address space until the call returns. It finishes the change if only
its own thread or process ends.

When the target ends, the next hold gives up the change with `NotFound`. The teardown
frees what the change had reserved and written. The changer releases any reference
that an unmap already took from the table
([ADR 0063](0063-delegated-process-control.md)).

Removal by a revocation follows the same steps, and so does a single page that the
kernel takes away or replaces by its copy. A revocation of a guard that the range
has, or would get, wins over a change that is not finished:

| Unfinished change | Result |
| --- | --- |
| Map | The kernel takes back what it wrote, by steps 2 and 3. The range is again what it was before. The call returns the error of the revoked handle. |
| Protect | The mapping with that guard goes away, and its range is free. The rest of the change finishes. The call returns 0, as if the revocation had come right after it. |
| Unmap | It finishes as asked. |

If the job of the address space is killed, its process ends. So a prepared change is
given up, and a caller in another job gets `NotFound`. If only the job of the caller
is killed, the change finishes. See [ADR 0048](0048-jobs-and-quotas.md). A running
thread of the address space can use a page before it is gone, which is an exception
to the no-effect rule of ADR 0044.

**One CPU and several.** The present kernel changes at most 512 pages in one hold of the
lock, and has one CPU, so step 3 is part of the hold that takes the access away. A
protect does step 2 for the whole range before step 4 begins. Two parts of the
range can show the same frame. If one part were already executable while the other could
still be written, a thread could change code that the kernel has prepared.

If a CPU faults on an old translation, the kernel resolves the fault and the program
does not see it. [ADR 0062](0062-several-cpus.md#faults-on-old-translations) says how the
kernel tells such a fault from a real one.

A program on another CPU can write to memory while the kernel copies it. So one
instruction copies each byte, and the kernel checks only its copy.
[ADR 0062](0062-several-cpus.md#copies-of-user-memory) says what such a copy promises.

**Code.** Before a page becomes executable, the kernel does the cache
maintenance the architecture needs. This covers protect, a new mapping that is
executable, and an absent page that arrives in one. A program that generates code
writes it through a read and write mapping and then calls `protect` for read and
execute. After step 3 no CPU can still write through the old translation, so the
maintenance in step 4 sees the final bytes. When the call returns, the code can run
on every CPU. A program that writes through a second view, after the executable one
exists, does its own maintenance.

### Address layout

A program reads its address limits and page size from `address_space_info`. The
limits are those of the address space the handle names, which can belong to
another process. The loader, the stack, the entry library, and every map
call obey the same limits. Every native process today has the 1 GiB window.
On x86-64, foreign processes created with a fault port in `process_create` (ABI 1.24)
receive the wider limits below.
The kernel checks syscall buffers against the caller's limits and target
operations against the named space's limits.

A process bound for foreign execution uses at most the lower half of the user
addresses that the CPU mode in use allows. That half ends at 2^46 on x86-64
with four-level tables and at 2^47 on ARM64 with 48-bit addresses. The range starts at
0x10000, because static Linux programs load near the start. It ends one page below the
end of that half, so the address after any instruction is at most the end that
`address_space_info` shows, see [ADR
0050](0050-exceptions-and-foreign-execution.md#creating-the-process). The upper half is
reserved from the first foreign process, so that a later execution mode can place a
supervising service there without moving the program.

## User copy

Today a call checks its buffers and then copies, and nothing can remove a
page in between. That ends when mappings can change and pages can be absent.

### The stages of a call

| Stage | Work |
| --- | --- |
| 1. Arguments | Check the handles among the arguments. Then check the numbers, including each length and count against its limit. |
| 2. Records | Copy each record or array that an argument points to, such as `MapRequest`. Then check its values, including each length and count in it. |
| 3. Nested arrays | Copy each array that a record points to, and check its values. |
| 4. The call itself | Run the loop below. |

A stage starts only when the one before it found no error. Everything that
bounds a copy is therefore checked before the copy, and a call never waits for the
page of a record before it has refused a bad handle argument. Each record is
copied once, and every later check uses that copy. The copies of stages 2 and
3 use the same loop, with the copy into kernel memory as the effect.

The loop has three steps.

1. **Check.** Take the lock and check everything that can have changed, in this
   order: the handles among the arguments, the mapping and access of every buffer,
   the handles in the records, the state of the objects, and the resources. A
   failure ends the call here. If the deadline has passed, the call ends with
   `TimedOut`.
2. **Wait if a page is absent, or if its range is changing.** Register the wait, ask
   for the page, release the lock, sleep, and go back to step 1. The thread keeps no
   page and no lock during the wait, and nothing it found before the wait counts
   afterward.
3. **Take effect.** If every page is present, copy and change kernel state in the
   same hold of the lock. This is the authorization point. The copy cannot
   fail, because removing a page or a permission needs the lock.

This gives one order of errors: stage 1, stage 2, stage 3, and then step 1. The
failure tables of this record and of ADR 0046 follow it. If several rows apply, the
first one wins.

The old `spawn` keeps one exception until the break. It reports `InvalidImage`,
`AbiMismatch`, and a missing thread or frame before a grant that the caller may not
give, as version 1.0 does. If a page of its arguments is absent, it checks the grants
before it waits. A grant that is closed during that wait therefore ends the call with
the error of the grant. The grants are checked once more when the child gets them.

Nothing is visible to any program before step 3 of stage 4. A call completes
once or returns an error. A partial copy never reports success. Every round checks
whether the thread is being ended.

A call that waits for an event, such as a message, checks its output buffers for
access before that wait. If the range of a buffer is changing, its access is not
known yet, so the call waits for the end of the change first. A call that fails for
another reason during the change, such as a passed deadline, reports that one.
After the event it runs the loop again. If another thread took the message during a
page wait, step 1 finds the queue as it now is and the call answers for that. The
one call that has an effect before a wait is `channel_call`. [ADR 0046](0046-handles-and-messages.md) lists what it still checks
after its request is queued.

These rules complete the steps.

- **How the kernel copies.** It uses its own mapping of physical memory, never the
  user address. [ADR 0034](0034-architecture-boundary-and-kernel-execution.md) limits
  that mapping to page tables and new frames today. This adds a third use. The kernel
  marks each page it writes as modified, as a write by the program would, so that no
  later eviction loses the data.
- **What may be a buffer.** Only normal memory. A buffer in device memory returns
  `InvalidArgument`.
- **What a waiting thread owns.** Memory or a kernel record that must survive a wait
  belongs to the thread object, and ending the thread releases it. An
  example is the pages of an object that is not created yet. The kernel stack of
  a thread counts as part of it, because a thread that has to stop unwinds first
  ([ADR 0059](0059-threads-thread-local-storage-and-vector-state.md)).
- **Input that changes.** Other threads and processes can write to a buffer during
  a call. The kernel reads each input byte once and uses what it read. The
  content is then any mix of the old and new bytes.
- **Ticketed copies.** ABI 1.25 checks a caller's buffer and the stopped foreign
  thread's range before copying. The object lock protects both sets of mappings
  and the ticket until the copy ends. One kernel buffer stages the source before
  any store, including when different virtual addresses alias the same frames.
  A wait registers in both spaces and at the stopped thread. The next round
  checks the receiver and the ticket again. See [ADR 0050](0050-exceptions-and-foreign-execution.md#memory-of-the-stopped-process).
- **Delivering a fault report.** ABI 1.22 checks both output ranges before
  taking a report and issuing a ticket. An unfinished mapping change can
  delay that hold. When the call retries it finds the current first report.
  See [ADR 0050](0050-exceptions-and-foreign-execution.md#failures).
- **Outputs that overlap.** Two outputs of one new call whose address ranges
  overlap return `InvalidArgument`. If two addresses show the same page, the
  bytes there are any mix of the two outputs. Kernel state stays correct in both
  cases. An output may overlap an input. The old calls accept an overlap and keep
  their order of writes, so the old `receive` writes the bytes of the message first
  and its handles after them.
- **Progress.** When memory is short, the kernel must still let a waiting call
  finish. The pages that a call found present or brought in stay in memory
  until it has tried once with all of them, within a limit on pages and time. This
  holds back eviction only. Unmap, protect, close, and revoke ignore it.

### Old calls that wait for a device

The old file calls, `spawn`, and `net_send` can wait for a device. They must not
hold the lock while they do. Until the break they follow these rules.

1. The call runs its checks and copies its input into kernel memory by the loop.
   It also reserves what it needs at the end, such as a handle slot for `open`.
2. The device work runs without the lock, on kernel memory only.
3. What the program can see happens at the end, in one hold of the lock: the
   output, the count, the new file offset, a new handle, and a new process. The
   kernel first checks the handle and the output buffer again. If one is no longer
   good, the call returns its error and the offset stays as it was.

Two calls on one open file take turns, and so do two operations inside the
filesystem. A turn is not a lock. A thread that waits for one holds no lock. A read
whose output page is absent at the end gives up its turn, waits for the page, and
starts again. If a thread is ended during the device work, that work finishes first
and then the turn is free.

If the effect is already on the disk, as after a write, the call looks up no handle
again and returns its documented result, also when the handle was closed meanwhile.

### Which operation wins

The operation that takes the lock first wins.

| Order | Result |
| --- | --- |
| Unmap, or a protect that removes the needed access, before the authorization point | The call returns `InvalidArgument` and has no effect. |
| A new mapping at the address, or a copy-on-write snapshot, before the point | The next round uses what is mapped then. |
| Revocation of a guard of the buffer's mapping before the point | The mapping is gone. The call returns `InvalidArgument`. |
| Revocation or close of a handle the call names before the point | The call returns the handle's error, `Revoked` or `InvalidHandle`. An old call returns `InvalidHandle` for both. |
| Any of these after the point | The call completes. Its bytes are in the object. The other operation then takes effect. |

A waiting call holds nothing that unmap, protect, close, or revoke has to wait
for. A pager that never answers can therefore delay only the calls that need its
page.

### Absent pages

The kernel registers the wait in the same hold of the lock in which it found the
page absent. An event between that and the sleep is therefore not lost. A wake-up
only starts the next round, so one too many does no harm. Every way out of the wait
removes the registration.

A round settles any change to a checked range before it asks for a page or
returns an earlier page refusal. The refusal stays pending while the mapping
changes, so a mapping or permission that went away takes precedence.
The wait records the address space of the page it asked for. A refusal in a
different space only wakes the call to check again. The pager still needs a
way to distinguish refusals of different pages within the same address space.
The test-only refusal applies to all threads waiting for an absent page of that space.

| Event during the wait | Result of the call |
| --- | --- |
| The page arrives | It starts the next round. The program sees no difference. |
| The mapping of any buffer of the call changes or goes away, not only of the one it waits for | It starts the next round, and step 1 decides. |
| Any handle the call needs is closed, moved, or revoked, or the ticket of ADR 0050 that it names becomes void | It starts the next round, and step 1 decides. |
| The pager refuses the page, fails, or ends | `PageUnavailable`, error code 22, no effect |
| No memory for a copy-on-write copy, or no room in the job that pays for it | `OutOfMemory` or `QuotaExceeded`, no effect. An old call returns `OutOfMemory` for both. |
| The deadline of the call passes | `TimedOut`, no effect |
| The thread or process is ended | The call never returns and has no effect |

If a call has no deadline, it waits until one of these happens. A thread
that touches an absent page itself waits the same way. If the page cannot be
supplied, the thread takes a page fault. After `channel_call` has queued its
request, every row that says "no effect" becomes `OutcomeUnknown`.

### Pins

A pin keeps a frame allocated and in place for a device that reads or writes it.
Only device access uses pins, and its record defines them. System calls take none.
A revoked domain does not report that work has stopped until every pin taken
through it is gone.

### Pagers stay resident

A pager, and each service it needs to supply a page, runs in an address
space marked resident. Its committed pages are never absent, so a call from a
pager never waits for a pager.

- Mapping a copy-on-write child or a pager-backed object there fails with
  `InvalidArgument`.
- Mapping an anonymous object there brings all its pages in first, and keeps
  them present for as long as the mapping exists.
- A writable mapping there, or a protect that adds write, fails with
  `InvalidArgument` while the object shares a page with a copy-on-write relative,
  as a parent does after its child was made. Otherwise the first write by the pager
  would need a copy.
- For the same reason the kernel refuses to make a copy-on-write child of an object
  that is already mapped there.

The right to mark an address space comes from the supervisor. The paging work
defines the pager protocol and that right. A service on the swap path must not
wait for swap when it maps a client's object. The memory pressure work has to
give it another way to use that memory, such as an object that is never swapped.

## What the first version leaves out

Copy-on-write, pagers, swap, lazy commit, resizing, atomic replacement of a mapping,
and large pages. Each has an additive path through a reserved kind, cache mode, flag,
or new call. Production programs get handles to another address space when
[delegated process creation](0063-delegated-process-control.md) is built.

Two rules bind the later work. A copy-on-write child shows the parent's
content at the moment of creation, and later writes on either side stay on
that side. A file that shrinks makes pages unavailable. It does not change the
size of an object.

## Alternatives

| Alternative | Why not |
| --- | --- |
| Pin the pages of a call before its effect, and keep the pins while it waits | A pager that never answers would then hold back a revocation. The pins would also need a limit, a count of restarts, and an owner when the thread is ended. A pin that never outlives the lock does nothing. |
| Copy a page at a time and wait in between | A failure leaves part of the data copied, and the caller has to interpret it. |
| Copy through the user address and recover from the fault | The copy can stop in the middle of an effect. It can also use an old translation of that CPU. A fault under the kernel lock would break [ADR 0034](0034-architecture-boundary-and-kernel-execution.md). |
| Refuse a call whose buffer is absent | Every program would have to touch its buffers first and could still lose the race. |
| Grant executable memory through a special handle | Zircon does this. The loader and each language runtime would need the grant, or every allocation another argument. The job policy gives the same strict default. |
| Refuse two mappings of one object, one to write and one to execute | The kernel would have to count both uses for each page. |
| Resizable objects | A receiver of a shared object could fault when the sender shrinks it. |

[Zircon's map call](https://fuchsia.dev/reference/syscalls/vmar_map) warns
about resizing for the same reason. It also limits a mapping by the rights of the
object handle.

## Consequences

- Every existing call with a user buffer moves to the loop above, also the old
  ones, except for device work as described. A call that takes something it cannot
  put back, such as a message or console input, takes it only in step 3.
- A copy happens under the lock, so each buffer has a size limit. The largest set
  of pages one hold needs is seven, for a message received at the limits of ADR
  0046.
- `memory_create` clears pages before it takes the lock. It does this in groups and
  gives up the CPU between them. Map, unmap, and protect change a limited number
  of page-table entries in one hold. After an unmap returns, no thread can reach the
  range.
- Creation commits every page. A program that wants a large sparse range
  reserves addresses and maps objects as it needs them.
- `runtime/native` gets a heap that grows through these calls. The one-shot
  static region stops being the only large buffer.
- Fixed limits of the present kernel have to grow with this work. The list of
  free frames holds 1,024, and a frame freed beyond that is lost. Ending one
  object can release 18 others, and an address space can now hold 256. The
  kernel has room for 64 objects, and a process goes from 3 to about 7. The heap
  is 4 MiB, and an object needs a list of its frames.
- The constants `user::WINDOW_START`, `user::WINDOW_END`, and
  `user::PAGE_SIZE` stop being part of the program contract at the break. The
  `MemoryRegion` kind keeps its number and becomes the memory object.

## Open decisions

| Decision | Owner | Deadline |
| --- | --- | --- |
| Who is charged for a copied page, within the cases that [ADR 0048](0048-jobs-and-quotas.md) names. What a thread sees is decided in ADR 0050. | Paging work | Before the freeze |
| Pager protocol, pager deadlines, and a file that ends inside a page | Paging work | Before the freeze |
| Limits on pages and time in the progress rule | Memory pressure work | With its tests |

## Invariants, tests, and evidence

[Invariants](../invariants.md) that change: F2, F4, and F6, because an object
holds references to frames and can free many. P1, because copies use the kernel's
mapping of physical memory. P3, because user mappings can go away and change.
P6, for the user range. U1, U2, U3, U9, and U12, for windows, permissions, and
teardown. U6, for the order of checks. U7, which the copy rules replace. V4 and V5,
for file calls that wait without the lock. O1 and O3, because mappings hold
references. A6, for the lock order. S1, S2, and S6, for waits inside a call.

| Test | Built with |
| --- | --- |
| Create, map, write, protect, unmap, and a fault after unmap | Memory objects |
| Each row of the failure table, with unchanged counts, also when only the last page of a range is refused. Pairs of rows, where the first wins. | Memory objects |
| A stale handle argument beside a record on an absent page returns `InvalidHandle` without a wait | Memory objects |
| Unmap with and without flag 1 over a reserved range, over one that is half mapped, and over one with a free page. A query follows each. | Memory objects |
| A memory handle without `TRANSFER` through the old `send` and `spawn` | Shared memory, in the first release where memory objects travel |
| A 1.0 program names `EXECUTE` or `TRANSFER` in each call that takes rights | Memory objects |
| Ranges at both ends of the address limits | Memory objects, and again for a foreign process and on ARM64 |
| Heap growth and release in cycles, with more than 1,024 frames, and with frame and object counts back at the start | Memory objects |
| Program code cannot become writable, and loaded data cannot become executable | Memory objects |
| Generated code runs after `protect` and after a new executable mapping. Writing to it then faults. | Memory objects |
| A test hook makes a buffer page absent. The call completes once, or returns `PageUnavailable` with no effect. | Memory objects |
| Two buffer pages, where the hook takes the first away while the second arrives | Memory objects |
| The hook runs unmap, protect, and a new mapping during the wait, and just before and after the authorization point. The test checks the result and the data. | Memory objects |
| The hook changes `MapRequest` during a wait | Memory objects |
| The page arrives between the end of the lock and the sleep | Memory objects |
| The hook unmaps a second buffer, or closes a handle the call needs, while the page never arrives. No registration is left afterward. | Memory objects |
| An unrelated map takes the last free range while a protect in the middle of a mapping is unfinished | Memory objects |
| Unmap, protect, and query of a range whose map needs several holds | Memory objects |
| The old `receive` with one address for its bytes and its handles, compared with the present result | Memory objects |
| An old file read whose output is unmapped during the device work: the offset stays. Two reads through one open file at the same time. A write whose handle is closed during the device work. | Threads, and again on SMP |
| The hook takes the queued message during the wait of a receive | Messages |
| Overlapping outputs, and two addresses of one page as outputs | Messages |
| Ending a thread that waits for a page, with counts back at the start | Threads |
| Unmap on one CPU while another uses the page, then a new mapping at the same address | SMP |
| `protect` to executable while another CPU writes | SMP |
| Ending a thread between the steps of a map, a protect, and an unmap | SMP |
| A buffer in device memory | Device access |
| `EXECUTE` refused and allowed by policy | Jobs |
| Revoke just before and just after the authorization point, and during a wait for a pager that never answers, with four CPUs | Revocation domains |
| Revoke the object handle and the address space handle during an unfinished map, and one of two mappings during an unfinished protect | Revocation domains |
| A pager supplies a call's buffer with four CPUs while it makes calls of its own. The pager ends during the wait. | Paging |
| A copy-on-write snapshot while a call waits for another page | Paging |
| A resident address space maps the parent of an existing child for writing, and adds write to a read-only mapping of it | Paging |
| Calls with several absent pages finish while memory is full. A page the kernel wrote keeps its data after eviction. | Memory pressure |

The first kernel to use these rules had one thread per process, so the ordering
tests use a hook. The `threads` case repeats changes, closes, and page faults with
real threads on one CPU. Record sizes and offsets passed a compile check. The
[status log](../status.md) says what has been built and run since.

This record extends ADR 0034 and depends on ADR 0044.
It revisits [0004](../archive/adr/0004-memory-foundation.md) and
[0011](../archive/adr/0011-processes-and-reclamation.md).
