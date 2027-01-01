# ADR 0059: Threads, thread-local storage, and vector state

- Status: accepted
- Date: 2026-12-29

## Decision and scope

A process can have several threads that share its address space and its handle table. The program
supplies their stacks and thread-local storage.

Ring 3 gets x87, SSE, and SSE2. The kernel saves that state when a user thread leaves the CPU and
has not finished, and loads it when one comes. It stays soft-float itself. Programs get a user
target of their own.

| Part | Built by |
| --- | --- |
| Everything below, unless a row names other work | Threads, Mechanisms stage |
| Locks for programs and detached threads | Built with private atomic waits in [ADR 0061](0061-atomic-waits-wait-sets-timers-and-clocks.md) |
| Threads in other processes, decided in [ADR 0063](0063-delegated-process-control.md) | Delegated process control, Mechanisms stage |
| The calls that read and write stored vector state | First static Linux program, Mechanisms stage |
| All of this on ARM64 | ARM64 user mode, Service boundary stage |

All steps of the [order of work](#order-of-work) are built. Only the calls that read and write vector
state are not. The calls for threads have the numbers 79 to 84 and are in ABI version 1.7. They are
provisional under
[ADR 0044](0044-kernel-abi-version-and-entry-library.md). Lazy switching, AVX, and several CPUs are
not included.

## Terms

| Term | Meaning |
| --- | --- |
| Mark | The note on a thread that it has to stop. It is never cleared. |
| Live | Started and not stopped, with or without a mark |
| Stopped | The thread has left its kernel stack for good and uses no memory of its process again. |
| Reaper | The step of the kernel thread that cleans up after stopped threads and ended processes |
| Thread pointer | The address of a thread's own data: the base of `fs`, or `TPIDR_EL0` on ARM64 |

## Threads

### Object and rights

A thread object has the existing kind 6 and a label, see [ADR 0046](0046-handles-and-messages.md).
`READ` allows waiting for its end, `WRITE` setting its class ([ADR 0048](0048-jobs-and-quotas.md)),
`ADMIN` starting it and binding a fault port ([ADR 0050](0050-exceptions-and-foreign-execution.md)),
and `DUPLICATE` copies. `thread_create` and `thread_self` return a handle with these four. It has no
`TRANSFER`, because a message cannot carry a thread yet.

Creating and starting are two calls, so that the creator can bind a fault port before the first
instruction. The first thread of a process has no special role and can leave while others go on.

### Start

A thread starts at `entry` with `rsp` equal to `stack` and the two arguments in `rdi` and `rsi`. The
other general registers are 0, `rflags` is 0x202, and the vector state is the initial state below.
There is no return address, so the runtime enters through a short assembly stub that aligns the
stack for Rust and calls `thread_exit` afterward.

**The program supplies the stack.** It maps the pages and keeps an unmapped guard page below them.
The kernel checks only the number. When `thread_wait` returns 0, the caller can free the memory.

### How a thread and a process end

| Event | Result |
| --- | --- |
| `thread_exit` | The calling thread stops. |
| The last live thread stops after `thread_exit` | The process ends with the reason exited and code 0. The old `wait` reports `Exited(0)`. |
| `exit` | The process ends with the code. |
| A fault that nobody handles | The process ends with the reason faulted, as the old `wait` reports today. |
| The last handle to the process goes | The process is killed. |
| The last handle to a created thread goes | That thread stops, because nobody can start it. |

ABI 1.20 implements the flag for a running process to outlive its handles and the
`process_end` call from [ADR 0063](0063-delegated-process-control.md).

The hold that ends a process stores the first reason, marks every live thread, and stops every
created one. An unhandled fault ends the whole process, because the faulting thread could hold a lock. Closing
the last handle to a live thread does not end it.

**No call ends one thread from outside.** The victim could hold the lock of the program's heap,
which would stay held for good. Fuchsia [does not
support](https://fuchsia.dev/reference/syscalls/task_kill) this either. [ADR
0063](0063-delegated-process-control.md) adds no such call.

## Stops and waits

### A stop is a result

A wake says only that something changed, except one [for a word](#one-form-for-every-wait). For a
mark, every kernel function that waits returns the result *ended*, and every caller passes that up
after it has given back what it holds. No program sees this result.

The mark is checked before a wait is registered, before the thread parks, after it wakes, and at the
start of each round of a call. These checks only return *ended*.

**A thread stops in two places only**, both with interrupts masked: before its first entry to user
mode, and before a return to user mode, after its call has unwound. A return from an interrupt or a
fault counts too. A marked thread that was switched out inside the kernel always goes on at its
saved place.

### One form for every wait

Page waits, `receive`, `wait_any`, `object_wait`, `channel_call`, `wait`, `thread_wait`,
`device_wait`, `atomic_wait`, `sleep`, the console `read`, and the wait inside `close` use one loop.
Each thread has one wake flag.

1. In a hold of `OBJECTS`, check the mark, the handles, whether the call can finish, and the
   deadline, in this order. If one of them ends the call, go to step 5.
2. In the same hold, clear the wake flag and register at each object. The thread keeps a list of the
   object identities and of what it waits for there.
3. Release the lock and mask interrupts. Park unless the wake flag or the mark is set, or input or
   time below ends the wait.
4. After the park, remove every registration on the list in a new hold. Go back to step 1 in that
   hold.
5. Every way out of the loop, an error too, removes the registrations before the hold ends.

Registrations are removed by object identity, because a sibling can close the handle.

**A wait for a page can end without the page.** The page was refused, or the deadline has passed.
The first of these stays the outcome of that wait: a refusal after the deadline is `TimedOut`. The
next round first checks what can have changed, which is the handles and the buffers. If they are
still good, the outcome ends the call before the round takes effect or waits again. So a call whose
buffer was unmapped at the deadline reports the buffer, and a page that arrives after the deadline
does not save the call. A refused page does not end a wait for a change of a mapping. After a page
fault such a wait has no deadline either.

**`channel_call` waits twice.** The first loop ends when the request is queued. The second one looks
only at the record of the call and its deadline, because every failure is `OutcomeUnknown` by then.
A passed deadline does not end the delivery of a reply that has arrived while its pages are there
([ADR 0046](0046-handles-and-messages.md#from-request-to-delivery)). A refused page does. The round
that queues the request settles a passed deadline after its allocations, because `OutOfMemory` comes
before `TimedOut` in the order of that record.

**Input and time stay conditions.** They set no wake flag. The park and the scheduler check them
with interrupts masked, as today: whether a console reader has input, and whether the deadline has
passed. A wait for the network device also leaves the park at the next poll time. That time is
separate from the caller's deadline and never ends the call.

**A wake for a word is more than a hint.** `atomic_wake` chooses the thread, takes it out of its
registrations, and notes that in its record. The next round returns 1, or passes the wake on if the
thread has a mark ([ADR 0061](0061-atomic-waits-wait-sets-timers-and-clocks.md#no-wake-is-lost)).

`sleep` returns only at its deadline or for a mark. Any other wake parks it again. `close`, and any
other call that removes or narrows a handle, wakes every waiting thread of the process, except those
that wait for a word. Such a wait depends on no handle. An endpoint
that is destroyed also wakes the threads registered at itself, not only at its peer.

### How long a stop can take

A marked thread makes no new system call, runs no user instruction, and never waits for a sibling, a
page, or the reaper.

| Phase after the mark | Bound |
| --- | --- |
| Parked, or between two groups of pages for a new object | Its next turn. It frees such pages. |
| A round, or the copy in it | That round |
| A map or an unmap that has marked its range | One pass to its end, with one turn for each group of 512 pages. The present range of 1 GiB has at most 512 groups. |
| A protect that has marked its range | Two such passes |
| A file call or `spawn` | A mark can end its wait for a turn. Cleanup and an in-progress change finish as described in [ADR 0062](0062-several-cpus.md#file-calls). Each disk request keeps its limit of 100 ticks. |
| Teardown of an ended process | One reference in each step of the reaper, after one hold that looks at each handle |

**A protect takes two passes.** It first takes the lost access away in the whole range, and then
gives the new access. ADR 0045 asks for this once siblings can run.

**An unfinished change of a mapping stays on the kernel stack of its thread.** [ADR
0045](0045-memory-objects-and-user-copy.md) promises that a change finishes if its thread is ended.
Once the range is marked, the thread only yields, and it stops after the last group. Until then the
live thread holds the process, and with it the address space. ADR 0045 gets the sentence "Until
other work can take over a change, the thread that runs it finishes it before it stops."

This changes with [ADR 0063](0063-delegated-process-control.md), whose part for address spaces is not
built yet. A change in the address space of an ended process will be given up, and its thread stops at the next hold.

### A page fault in a changing range

A sibling can touch a page of a range that is being mapped, protected, or unmapped. Today that ends
the program.

1. The handler reads the address and the error bits before interrupts are on again. It runs on the
   thread's own kernel stack with no lock held, so it can wait as a call does.
2. In a hold of `OBJECTS`, it looks for an unfinished change that covers the address. The
   permissions after that change decide at once.
3. If they allow the access, the thread waits in the common form for the end of that change, returns
   to the same instruction, and tries again.
4. If they do not, or if the range is being unmapped, the fault is real and follows the fault-port route of [ADR 0050](0050-exceptions-and-foreign-execution.md).
5. If there is no such change, the same hold compares the record of the mapping with the entry in the
   page tables. If both allow the access, only the translation of this CPU was old. The handler drops it,
   and the thread tries again. [ADR 0062](0062-several-cpus.md#faults-on-old-translations) has every case.
   In all others the fault is real.

The thread waits for the end of one change only. A change that is over before the first hold counts as if it
had come before the access. The wait allocates nothing, and a mark ends it.

The mark on a range is one bit today. It also gets the permissions after the change, which are none
for an unmap. ADR 0045 lets every fault in a marked range wait, and gets the sentence "A fault waits
only if the permissions after the change allow the access. Otherwise it is real at once."

## Ownership and teardown

### Who holds what

| Holder | Holds one reference to |
| --- | --- |
| A handle, in a table or in a queued message, and `spawn` for a child that has none yet | Its object |
| A process | Its address space, and each created or live thread |
| A live thread | Its process |
| The reaper | Each process that has ended and has no live thread, until it is settled and all that it dropped is gone |
| A created or stopped thread | Nothing |

A process and its live threads hold each other. Every end of a process marks its threads and so
opens that circle. A stopped thread is off the list of its process, and only handles keep its
object, which has just the exit record. The kernel stack, the save area, and the registers belong to
the scheduler slot, which is free again.

**The last handle.** Only the release of a handle asks whether it was the last one, in the same
hold. For a process it was if only the references of its live threads and of the reaper are left. For
a created thread it was if only that of its process is left. The first thread starts without a
handle, so this never stops it early.

### A live thread stops

1. The mark is set, by the end of the process or by the thread's own `thread_exit`.
2. The thread unwinds. It removes its registrations and gives back what it took.
3. Before the return to user mode, with interrupts masked and no lock held, it stores its exit
   record in its slot and switches away for good. Its vector state is not saved.
4. The reaper runs in the next turn of the kernel thread. In one hold it frees the slot and the
   stack, copies the record into the thread object, takes the thread off the list of its process,
   drops the thread's reference to the process, and wakes those who wait for the thread.
5. If no live thread is left, the same hold ends the process, unless it had ended before, and stops
   its created threads. Nobody sees the end yet. A send before the first step of the teardown is a
   send to a process that is about to end: it succeeds, and the message is dropped with the queue.
6. The same hold gives the process to the reaper for the teardown below. The reaper has a reference
   from then on.
7. The process's reference to the stopped thread is dropped in the same hold. The object holds
   nothing, so nothing else goes with it.

Steps 4 to 7 are one hold. So outside it, the references to a process are always its handles, its
live threads, and that of the reaper, and none is taken for another.

**A created thread** is never in the scheduler. The hold that stops it writes its record, frees its
slot and stack, takes it off the list, wakes its waiters, and drops the reference.

Nothing here allocates or needs a free slot of any table, so a stop works when all are full.

### A process is destroyed

The teardown starts when all threads have stopped, also if a handle to the process exists. No handle
of the process closes before that, as [ADR 0052](0052-service-lifecycle.md) requires. [ADR
0063](0063-delegated-process-control.md#the-end-of-a-process) has the whole order and its reasons.
Until then an ended process with a handle left in its parent kept its table and memory.

1. The reaper links the process into its list through a field of the object. Each process on the
   list gets one step in turn.
2. One hold withdraws the rights of all new channel ends in the table. Then each step tells those
   who watch one end and closes its handle. The queue of an end goes with the one handle that had
   `READ`, also if other handles keep the end.
3. The reaper closes one of the other handles in each step, outside the lock.
4. It releases the address space, which gives back its mappings one after another.
5. The process is settled. `wait` returns, and only the record is left.
6. When every process that this one dropped is gone, the reaper drops its reference. If no handle is
   left, this frees the slot of the object, and settles the link below. Now this process is gone.

**The release list cannot overflow.** Every release starts with one reference: a step of the reaper
takes one, and a failed `process::create` gives its parts back one after another. An endpoint adds
the handles of its queue, which are up to 32: 4 messages with 8 handles each. An endpoint in that
queue can have handles in its own, but no endpoint among them. A reference leaves the list before
those it held join. So at most 31 + 32 = 63 wait, and the list has room for 63. A process adds
nothing, even if a message could carry one, because its last reference goes to the reaper. A created
thread adds nothing either, because it holds nothing.

A `channel_call` that ends gives back up to nine references: its endpoint and the eight handles of a
reply that was not delivered. A send that discards a reply gives back its eight handles. Each of them
starts a release of its own, so 63 stays the bound. Together on one list, the eight handles of a
discarded reply could need 7 + 31 + 32 = 70 places. The endpoint of the call adds no queue. When the
call has the last reference, no handle is left, and the queue went with the reader.

The record of a call lies in the thread object and not on the kernel stack, because the thread that
replies has to find it. It gets there through the entry at the endpoint and the generation-checked
identity of the calling thread. Only the calling thread takes the record out again, on every way out
of the call. So a stopped thread has none, and neither the reaper nor the destruction of an object
has a part in it.

### Closing the last handle

`close` keeps its promise from 1.0. When it returns, the threads of the process have stopped, and
its slots, objects, frames, file pins, and channel ends are free. This includes every process whose
last handle went with it. Nobody waits when the last handle goes in another way, such as with a
dropped message or the end of a parent, because no program can observe that return.

With the messages of [ADR 0063](0063-delegated-process-control.md), which are not built yet, a queue
can hold the last handle to a process. If the teardown of a process discards such a queue, the
dropped process gets a link too.

| Record | Owner | Made | Removed |
| --- | --- | --- | --- |
| The link from the dropped process to the one that dropped it, and the count of such links there | The reaper | In the hold that drops the last handle | In the hold in which the dropped process is gone, so exactly once |
| The entry for the waiting thread | The wait | In step 2 of the common form | On every way out of the wait |

- A mark removes only the entry. The link stays, and the reaper goes on.
- After a mark between the drop and the registration, step 1 ends the call, and there never was an
  entry.
- If the dropped process is gone before the registration, its identity is stale, and step 1 finishes
  the call.
- A failed `spawn` drops the only reference to a child that never ran. The child's created thread
  stops at once, the child gets a link, and `spawn` waits as `close` does. Before the process object
  exists, `spawn` frees the parts itself.
- The kernel thread makes no link and does not wait. A close there runs the reaper's steps and lets
  user threads run in between.

A process with a count above 0 is not yet gone, so a closer also waits for a third process that the
teardown reaches.

**These waits have no circle.** A dropped process waits only for its marked threads, for the reaper,
and for the processes it dropped. Marked threads and the reaper wait for nobody. Before it makes a
link, the kernel walks along the links, starting at the dropping process itself. If it meets the
dropped process, it makes no link and counts nothing. So the links form a tree. In that case every
process on the walk has lost its last handle, so its threads are marked, and none of them returns
from `close`.

If a process drops itself, the walk ends at its start. If two drop each other, the second link is
not made. All of them are freed.

### Limits

At most 32 threads exist in the system and 16 in one process. Created and live threads count, and
those that the reaper has not reached, but not the kernel thread. The stacks of 16 KiB are mapped at
boot (P6), which takes 512 KiB for all 32. `ThreadSet`, a `u64`, replaces the smaller sets of slots.

A stopped thread takes no slot, but while a handle names it, it takes one of the 2,048 object slots and
one of the 256 handles. So a program that keeps a handle to each thread reaches the 256 handles
first.

The kernel thread waits up to 320 ms for its turn beside 32 busy threads (S3), until the shares of
ADR 0048 exist.

## What several threads change

One CPU runs, and only ring 3 is preempted. So a sibling runs only where a call waits or yields, or
between two calls. Beyond the sections above, these places change:

| Place today | Race | New rule |
| --- | --- | --- |
| A call knows only its process. Pages of a new object (`building`) are found through it. | Two threads overwrite each other's pages. | A call knows its thread. The pages stay on the kernel stack, which is part of the thread, and unwinding frees them. |
| `wait` sleeps on the slot of the child. | The slot can get another thread. | It registers at the process object. |
| Two threads wait at one endpoint. | One message arrives. | Both wake, and one gets it. A new call returns `Busy` to the other. An old one waits again. |
| `wait_any` reports an entry, and `object_wait` conditions. | A sibling is faster. | The result is a hint. |
| `spawn` starts the child, then inserts its handle. | The insert can fail while the child is live. | It inserts first. The start cannot fail, because the slot is reserved. |
| The holder of the runtime's heap lock keeps it across system calls. | A sibling can occupy the CPU while the owner needs it. | A contender parks on the lock's private atomic word. |

**File calls and `spawn` do not give up the CPU** between their last check and their effect. This is
the rule until several CPUs run. The turns of ADR 0045 come with that work.

**The console claim** belongs to the process, no longer to a slot. It begins when a thread parks in
a console `read`. It ends when the process loses its last console handle with `READ`. At the latest
that is in the teardown, also if nobody calls `wait` ([ADR
0063](0063-delegated-process-control.md)).

## Vector state

### What is enabled

| Register | Setting | Reason |
| --- | --- | --- |
| `CR0` | `EM` 0, `TS` 0, `MP` 1, `NE` 1 | x87 and SSE run, and an x87 error is `#MF` |
| `CR4` | `OSFXSR` 1, `OSXMMEXCPT` 1 | SSE runs, `FXSAVE64` includes the XMM registers, and an SSE error is `#XM` |
| `CR4` | `OSXSAVE` 0 | `CPUID` tells programs that AVX cannot be used, and `xgetbv` and AVX are `#UD` |
| `CR4` | `FSGSBASE` 0 | Programs cannot read or write the bases of `fs` and `gs` |
| `EFER.FFXSR` | Read at boot, and cleared only if it is set | On AMD it makes `FXSAVE64` in the kernel skip the XMM registers. On Intel the bit is reserved. |

Boot needs the `CPUID` bits FPU, FXSR, SSE, and SSE2. Without one of them it stops with a message
that names it, before it sets `CR4`.

**`FXSAVE64` and not `XSAVE`.** x87 and SSE fit into its fixed 512 bytes. `XSAVE` adds a variable
size and a header to check, and QEMU's default CPU lacks it.

### The switch

Each user slot has a save area of 512 bytes, aligned to 16, in one array beside the scheduler. The
thread pointer lies next to it. With the padding that is 528 bytes for each slot, and 16.5 KiB for
the 32 slots. In the thread object it would enlarge
the record of each thread, which is on the heap. Preparing a new thread writes the initial state into its area. Saving and
loading follow the table below and are never lazy.

Interrupts are masked from before step 1 until the new thread is back in its own code. Only step 1
takes a lock, and it releases it.

| Step | What | When | Published afterward |
| --- | --- | --- | --- |
| 1 | Under the scheduler lock, choose the new thread and set both states. | Always | The choice |
| 2 | `FXSAVE64` into the area of the old slot | The old one is a user thread that has not stopped. | The old area is complete. |
| 3 | `FNINIT`, and directly after it `FXRSTOR64` from the new area | The new one is a user thread, also after the kernel thread. | |
| 4 | Load 0 into `ds`, `es`, `fs`, and `gs`. Then write the two stored bases. The base of `fs` starts with the thread pointer and the base of `gs` starts at zero. [ADR 0050](0050-exceptions-and-foreign-execution.md) lets a fault answer change both. | As step 3 | |
| 5 | Set the kernel entry stack. | As step 3 | The next entry from ring 3 uses it. |
| 6 | Load the address space. | Always | |
| 7 | Store the running thread and process. | Always | Calls and the timer see the new thread. |
| 8 | Save the old stack pointer and load the new one. | Always | The old thread can be resumed. |
| 9 | On the new stack, go on at the saved place in the kernel. A new thread goes to its first entry to user mode. | Always | |

- The kernel uses no vector register and no address relative to `fs` or `gs`, also in a panic. Only
  the switch runs `FXSAVE64`, `FNINIT`, and `FXRSTOR64`, each at one place. So the kernel thread can
  run with the values of the last program in them.
- None of the three waits for a pending x87 error. The error moves with its thread.
- `FXRSTOR64` cannot fault. The area is aligned, and its `MXCSR` came from the CPU, the initial
  state, or the check below.
- An NMI or a kernel fault inside the switch is fatal. That path reads neither the running thread
  nor its area.
- Both bases are written after the selectors. Loading 0 clears the base on Intel but can keep it on
  AMD.
- The switch never looks at the mark and never stops a thread.
- The selector registers are not part of the interface, also not of version 1.0. They may read as 0
  at any time.
- **`gs` on several CPUs.** Step 4 is right as long as the kernel keeps nothing there. It never does: a
  CPU finds its data through the task register ([ADR 0062](0062-several-cpus.md#data-of-each-cpu)), and
  the `syscall` entry of [ADR 0050](0050-exceptions-and-foreign-execution.md#syscall-without-swapgs)
  uses no base. With that record, step 4 writes the base of `gs` that belongs to the thread instead of
  0.

**Why `FNINIT`.** On AMD, `FXSAVE64` and `FXRSTOR64` skip the x87 pointers unless an error is
pending, so a program could read addresses of another one, see [this
advisory](https://www.freebsd.org/security/advisories/FreeBSD-SA-06:14.fpu.asc).

### Initial state and errors

The x87 control word starts as 0x037F and `MXCSR` as 0x1F80: all errors masked, round to nearest,
extended precision for x87. Every x87 register is empty, and everything else is 0. A new thread does
not inherit the settings of its creator.

| Exception | From ring 3 | From the kernel |
| --- | --- | --- |
| `#MF` (16), `#XM` (19) | Arithmetic fault, class 5. `#MF` comes at the next waiting x87 instruction. | Fatal, and cannot happen |
| `#NM` (7) | Class 4. It cannot happen while `TS` and `EM` are 0. | Fatal |
| `#UD` (6), for AVX, `xgetbv`, `rdfsbase` | Class 3 | Fatal |

On AMD, a program without a pending error can see its x87 pointers as 0 after a switch.

### The stored format

`VectorState` in `abi::arch::x86_64` is the format for debuggers, signal frames, and `fork`. The
save area stays as the CPU writes it. The kernel builds this record from it while the thread is held
at a stop of ADR 0050. A held thread is live and owns its slot. Its state is saved when no CPU claims it
any more, so the kernel waits for that first. So registers, vector state, and thread pointer come from
one moment.

| Offset | Field | Size | Meaning |
| --- | --- | --- | --- |
| 0 | size | `u32` | 576 |
| 4 | format | `u32` | 1. Every other value is refused. |
| 8 | components | `u64` | 3: bit 0 for x87, bit 1 for SSE |
| 16 | reserved | 48 bytes | 0 |
| 64 | image | 512 bytes | Below, with the offsets of `FXSAVE64` |

| Offset | Field | Handed out | Taken from a program |
| --- | --- | --- | --- |
| 0 | Control word, `u16` | Bits 0 to 5 and 8 to 12 as saved, bit 6 as 1, the rest 0 | The same |
| 2 | Status word, `u16` | As saved, but bits 7 and 15 are put right: 1 exactly if an error is flagged and not masked | The same |
| 4 | Used registers, `u8` | As saved | Any value |
| 6, 8, 16 | Opcode `u16`, instruction and data pointer 2 `u64` | Kept if bit 7 of the status word is 1 after it was put right, otherwise 0. Opcode bits 11 to 15 are 0. | The same |
| 24 | `MXCSR`, `u32` | As saved, with each bit outside the mask of this CPU as 0 | A bit outside the mask of this CPU returns `InvalidArgument`. |
| 28 | `MXCSR_MASK`, `u32` | The mask of this CPU | Ignored |
| 32 + 16 *i* | x87 register *i*, 10 bytes | As saved | Any value |
| 160 + 16 *i* | XMM register *i*, 16 bytes | As saved | Any value |
| 5, 42 + 16 *i* (6 bytes), 416 to 511 | Reserved | 0 | Any other value than 0 returns `InvalidArgument`. |

Without a pending error AMD does not save the pointers, and an old value could be left in the area.
The Linux service adds and removes what a Linux signal frame has from offset 464.

The kernel copies a state from a program into aligned memory of its own, checks the copy, and loads
only that. A wrong size, format, component, or reserved header field returns `InvalidArgument`. A
state that this kernel handed out on this CPU is always accepted. The mask comes from one `FXSAVE64`
into zeroed memory at boot. If the field is 0, the mask is 0xFFBF.

ARM64 has the same header with component bits of its own.

## Thread-local storage

**The kernel keeps one thread pointer for each thread** and never reads the memory there.
`thread_start` sets it, and `thread_set_pointer` changes that of the caller, in the slot and in the
register, with interrupts masked. The value is 0 or any address below the end of the range, as ADR
0050 says for `fs_base`. Another value could fault in the kernel.

It is a call because QEMU's default CPU lacks `wrfsbase`.

| | x86-64 | ARM64 |
| --- | --- | --- |
| Pointer | Base of `fs` | `TPIDR_EL0`, which the program writes itself. Any value. |
| Block | Below the pointer (variant II) | Above it (variant I) |
| At the pointer | 64 bytes: the pointer itself, a `u64` 0, and 48 bytes for the runtime | 16 bytes for the runtime |
| Start of the block | `tp - o`, with the smallest `o` of at least `p_memsz` for which `tp - o` equals `p_vaddr` modulo `p_align` | `tp + 16 + ((p_vaddr - 16) mod p_align)` |

The pointer is a multiple of the larger of 16 and `p_align`. `p_align` of 0 counts as 1 in every
formula. This record reserves `fs` for the runtime.

**`elf-check` accepts one `PT_TLS`** and maps nothing for it. It refuses the program in these cases:

| Subject | Refused when |
| --- | --- |
| Count and version | There is a second `PT_TLS`, or the program has no note or that of version 1.0. Such a program could not set the pointer. |
| Alignment | `p_align` is not 0, 1, or a power of two up to 4,096. |
| Size | `p_memsz` is below `p_filesz` or above the 480 KiB of a whole program, or the address range overflows or leaves the window. |
| Flags | `PF_X` is set, or `PF_R` is not. |
| Bytes in the file, if `p_filesz` is not 0 | They leave the file or the file part of one readable `PT_LOAD`, have another distance between offset and address than it, or offset and address differ modulo `p_align`. |

`p_filesz` of 0 is valid, and so is `p_memsz` of 0. Another version still gets `AbiMismatch` before
any of these.

**The linker script reserves the first block,** because it must exist before the heap. It gives
`.tdata` an address that is a multiple of `p_align`, so `o` is `p_memsz` rounded up. In `.bss` it
reserves `o` bytes and the 64 at the pointer, aligned to the larger of 16 and `p_align`. The entry
code copies `p_filesz` bytes and sets the pointer before other Rust code runs.

**For later threads,** the runtime reserves one range: a guard page that stays unmapped, the stack,
and the block with the 64 bytes. It copies the template and zeroes the rest.

**The runtime supports joining and detaching.** A failed start closes the handle and frees the range.
A dropped join handle detaches the thread. The next spawn, join, or handle drop checks if it has
stopped. When the closure has returned and the worker released its result, the runtime can free the
range. The range of a thread that leaves with `thread_exit` before then stays until the process ends,
because values on its stack can still be in use. See [ADR 0061](0061-atomic-waits-wait-sets-timers-and-clocks.md#the-runtime).

A program of version 1.0 has no call to set the pointer and no thread-local variables. The runtime
lets it run without a pointer.

## The user target

Programs are built for `x86_64-axiom-user`, a target file in `runtime/targets/`, with `core` and
`alloc` from the source in the pinned toolchain.

| Property | Value | Reason |
| --- | --- | --- |
| CPU | `x86-64`, which has SSE2 | AVX stays off. |
| Operating system | `none` | A Linux name would make crates issue Linux calls. |
| Thread-local storage | On, local-exec | One image, one block. Rust needs its unstable feature `thread_local`. |
| Red zone | On, 128 bytes | The kernel never writes to a user stack. |
| Relocation model | `pic`, linked without PIE | The programs lie at 512 GiB, which 32-bit addresses do not reach. |

On `x86_64-unknown-none`, turning SSE on will become an
[error](https://github.com/rust-lang/rust/issues/162235). Each toolchain update checks the target
file again, because its format is not stable.

- **Settings.** The image build and a Clippy step share `-Zjson-target-spec`,
  `-Zbuild-std=core,alloc`, `-Zbuild-std-features=compiler-builtins-mem`, and the list of programs in
  `tools/programs.sh`, and the flags in `.cargo/config.toml`. Each package keeps
  `x86_64-unknown-none` as its Cargo default, because pinned Cargo panics otherwise. So a command
  for the whole workspace still checks the programs for that target.
- **Version note.** Every program for this target carries the version of its kernel, and the packer
  refuses any other note. Archived 1.0 programs are named one by one. A kernel since 1.1 refuses
  another version with `AbiMismatch`. A 1.0 kernel ignores notes, and the program faults at its
  first SSE instruction.
- **Reproducible archives.** The build also replaces the path of the library source with
  `/rustc/<commit>`, as the toolchain's own builds have it. Archives from Linux and macOS must be
  equal. `tools/check-programs.sh` refuses a program that names a path of the build machine.
- **Portable crypto stays,** with the settings that force it. An update of a crate could change it
  unseen, so the same script refuses a program with an AES, carry-less multiply, SHA, or AVX
  instruction.
- **Licenses.** The release already has the notices of the rebuilt Rust libraries.
- **ARM64** programs use `aarch64-unknown-none`.

## Calls and records

Every change to these calls raises the minor version. They get provisional numbers in this order,
after those of the new message calls.

| Call | Arguments | Right | Result |
| --- | --- | --- | --- |
| `thread_self` | None | None | Handle |
| `thread_create` | Process or 0, flags 0, name pointer or 0 | `WRITE` on a process handle | Handle to a created thread |
| `thread_start` | thread, pointer to `ThreadStart` | `ADMIN` | 0 |
| `thread_exit` | code `u64` | None | Does not return |
| `thread_wait` | thread, deadline, pointer to `ThreadExit` | `READ` | 0 |
| `thread_set_pointer`, in `abi::arch::x86_64` | value `u64` | None | 0 |

`thread_self`, `thread_create`, `thread_exit`, and `thread_set_pointer` join the closed list of
calls without a handle in ADR 0044. They act on the caller or its own process. A deadline is a
time of the monotonic clock in nanoseconds ([ADR
0061](0061-atomic-waits-wait-sets-timers-and-clocks.md#calls-and-units)): with 0 the call asks once,
and `u64::MAX` never passes.

`ThreadStart`, 48 bytes, is in `abi::arch::x86_64`, because ADR 0044 keeps thread-local setup out of
generic records. Each architecture defines its own.

| Offset | Field | Size | Accepted values |
| --- | --- | --- | --- |
| 0 | entry | `u64` | From the lowest address of the range to below its end, both from `address_space_info` |
| 8 | stack | `u64` | A multiple of 16, above the lowest address and up to the end itself |
| 16 | thread_pointer | `u64` | As for `thread_set_pointer` |
| 24, 32 | argument 0 and 1 | 2 `u64` | Any |
| 40, 44 | flags, reserved | 2 `u32` | 0 |

`ThreadExit`, 16 bytes: the code at 0 as `u64`, which is 0 except for reason 1, the reason at 8 as
`u32`, and a reserved `u32` 0 at 12. The reasons are 1 exited, 2 faulted, and 3 ended with its
process.

### Failures

The rows follow the [stages of a call](0045-memory-objects-and-user-copy.md#the-stages-of-a-call).
In each table the first row that applies wins, and none has an effect. The handle is checked again
in every round.

`thread_self`: no handle slot is free, `OutOfMemory`. `thread_exit` cannot fail.
`thread_set_pointer`: a value that is not 0 and not below the end of the range, `InvalidArgument`.

| `thread_create` | Result |
| --- | --- |
| A stale process handle, another kind, or no `WRITE` | `InvalidHandle`, `WrongKind`, `AccessDenied` |
| A flag that is not 0, or a name outside the caller's range, unmapped, or unreadable | `InvalidArgument` |
| A page of the name cannot be supplied | `PageUnavailable` |
| A name with an unaccepted byte or padding | `InvalidArgument` |
| The target has ended | `NotFound` |
| A process other than the caller is already running | `Busy` |
| 16 threads in the process, or no free thread slot, object, or handle slot | `OutOfMemory` |

| `thread_start` | Result |
| --- | --- |
| A stale handle, another kind, no `ADMIN` | `InvalidHandle`, `WrongKind`, `AccessDenied` |
| The record is outside the range, not mapped, or not readable | `InvalidArgument` |
| A page of the record cannot be supplied | `PageUnavailable` |
| A field with a value that is not accepted | `InvalidArgument` |
| The thread has stopped | `NotFound` |
| The thread is live | `AlreadyExists` |
| An unstarted thread belongs to a process other than the caller that is already running | `Busy` |

| `thread_wait` | Result |
| --- | --- |
| A stale handle, another kind, no `READ` | `InvalidHandle`, `WrongKind`, `AccessDenied` |
| The output is outside the range, not mapped, or not writable | `InvalidArgument` |
| The thread is the caller | `InvalidArgument` |
| The thread has stopped, and a page of the output cannot be supplied | `PageUnavailable` |
| The thread has stopped, and the output is present | 0, also if the deadline has passed |
| The deadline has passed | `TimedOut` |

Several threads can wait for one, and each gets the record. If the process ends before a call takes
effect, the call never returns. If `exit` comes before the last `thread_exit` has taken effect, the
process ends with the code of `exit`.

ABI 1.20 implements the changes in [ADR 0063](0063-delegated-process-control.md).
`thread_create` takes a process handle and a name, and its thread handle has no more rights than
the process handle. `thread_start` checks addresses against the limits of the target, and returns
`Busy` for an unstarted thread in a running process other than the caller. A thread of a foreign process starts
with the pointer 0, see [ADR 0050](0050-exceptions-and-foreign-execution.md#threads).

## The architecture interface

These join the contract of [ADR 0047](0047-kernel-architecture-interface.md).

- Bring-up checks and enables vector state once, before user code, or stops the boot.
- An opaque type holds vector state and thread pointer, has an initial value, and allocates nothing.
  Save and load are steps 2 to 4 of the switch.
- One operation checks a thread pointer and sets it for the running thread.
- Every return to user mode asks common code for the mark, and a fault from user mode can return to
  its instruction.

## Alternatives

| Alternative | Why not |
| --- | --- |
| Drop the kernel stack of a thread that ends in a wait, as today | Each value that lives across a wait then needs another owner and a worker that finishes it. |
| `close` returns before the process is gone | A 1.0 program that closes a child and spawns again could get `OutOfMemory`. |
| Lazy switching with `#NM` | seL4 [left that design](https://sel4.github.io/rfcs/implemented/0180-fpu-switching.html). |

## Consequences

- These [invariants](../invariants.md) change: I7, which is replaced, and U7 to U9, O1, O3, O4, S2
  to S7, U11, C1, X3, X6, G4, G7, R4, and N7. G8 is new.
- The cost of a switch with 512 bytes to save and load is not measured.

## Order of work

Every case passes after each step, and each step is right without the next one.

| Step | Content |
| --- | --- |
| 1 | Vector state: `CPUID` check, control registers, save areas, the switch with both bases as 0, initial state, `VectorState` with its check. Everything that describes the old ban. |
| 2 | Marks, waits, faults in a changing range, ownership, reaper, last close, order in `spawn`, console claim, `ThreadSet`, protect in two passes. Still 8 slots and one thread in each process. Both sentences for ADR 0045. |
| 3 | The calls, 32 slots, the thread pointer in the switch, the heap lock |
| 4 | `PT_TLS`, linker scripts, threads in the runtime |
| 5 | The user target for all programs, its Clippy step, the check of the note, equal archives |

## Open decisions

| Decision | Owner | Deadline |
| --- | --- | --- |
| Turns at a file, and the two points below | Work on several CPUs | With that work |

ADR 0063 has settled which right ends a process, and that no call ends one thread.

These points are right on one CPU, because kernel code is not preempted. Several CPUs change them:

- **The mark after an interrupt.** Only an interrupt that switched threads looks for the mark today.
  Another CPU can mark a thread that runs in user mode, so then every return to user mode has to
  look, and the mark has to interrupt that CPU.
- **Endpoints in a queue that is released.** An endpoint leaves the queue of another one in one
  hold, and its own reference is dropped in a later one. Another CPU can put handles into its queue
  in between. The bound of 63 has to hold for that order too. The same is true of the handles of a
  reply that a call gives back. A reply that a send discards was never in a queue, so there is nothing
  to keep. [ADR 0062](0062-several-cpus.md#endpoints-in-a-queue-that-is-released) has the rule, and it
  is built.

## Tests and evidence

Each case runs in debug and in release on QEMU's software emulation.

### Step 1

`fpu-preempt` uses programs in assembly. Each compares its values across at least 50 switches that
the kernel has counted, on the default CPU and on `max`.

| Check | Change that must fail it |
| --- | --- |
| Two processes keep different values in all 16 XMM registers, all 8 x87 registers, `MXCSR`, and the control word. | No save, or no load |
| One program alone keeps its values, so every switch has the kernel thread on one side. | Saving or loading only between two user threads |
| A program that checks only its start runs in a slot that another one filled. | No initial state |
| A program unmasks x87 division by zero, divides, and spins across switches beside another x87 program. Its next `fwait` faults with vector 16. The other sees no error. | `FINIT`, or another waiting instruction |
| A program loads the user data selector into `ds`, `es`, `fs`, and `gs`. After a switch they read as 0, and a new program starts with 0. | Selectors not loaded |
| The kernel compares `CR0`, `CR4`, and `EFER` with the table of settings. | One wrong bit |
| `sched`: SSE and x87 programs now finish. AVX and `xgetbv` are contained with class 3. | `OSXSAVE` on |
| CI disassembles the kernel: no vector register, exactly one each of `fxsave64`, `fninit`, and `fxrstor64`, and `fninit` directly before `fxrstor64`. | The 32-bit forms, a vector instruction, or a path without `FNINIT` |
| Host tests: the layout of `VectorState`, each row of its image table in both directions with each reserved bit and byte, stale pointers without a pending error, an unaligned source, `CPUID` without each of the four bits, and a mask field of 0 | A copy of the area as it is, or no check of `MXCSR` |

### Later steps

| Step | Check | Change that must fail it |
| --- | --- | --- |
| 2 | A kill in every kind of wait, between groups of a map, a protect, and an unmap, and before the first entry. Every change is finished, and counts return to the start. | A path without the check of the mark, or a stop in the switch |
| 2 | An archived 1.0 parent closes a running child that has a child, and spawns at once, 50 times with full slots. A peer sees the channel closed. | A `close` that returns early or waits for one process only |
| 2 | A hook makes two processes drop each other, a process drop itself, and a closer end before and during its wait. | A circle, or a lost link |
| 2 | Input arrives just before the park. A wait for the network has no deadline. | A wake flag instead of the condition |
| 2 | An early wake of `sleep`. A handle closed before and during the park, while another handle keeps the endpoint alive. | `sleep` ends early. Registrations removed by handle. |
| 2 | A stop and a teardown with full tables | An allocation |
| 3 | `threads`: the first thread leaves first, the last one ends the process with 0, one of three faults, `exit` beside a created thread for which a sibling waits, and 200 threads in turn without a handle | A stopped thread that keeps its slot or object |
| 2 with a hook, 3 | A sibling loads from, stores to, and runs code in a range during a map, a protect, and an unmap of several groups, also while changes repeat. | A fault that ignores the permissions after the change, or a wait for more than one change |
| 3 | Two threads in `memory_create`, in the heap, and at one endpoint | Pages found through the process |
| 3 | `threads-negative`: each failure row, pairs where the first wins, and each limit | Rows in another order |
| 3 | Each thread keeps its thread pointer across switches, and sees a new one directly after the call. | The base not loaded |
| 4 | `tls`: variables with data, with zeros only, and with alignment 64 and 4,096, in first and later threads. Four threads compute with their own rounding modes. | A block not zeroed, or a wrong offset |
| 4 | Host tests: each `PT_TLS` row, and the formulas with alignments 0, 1, 16, 64, and 4,096 and addresses that are no multiple | An unchecked remainder |
| 5 | An SSE program gets `AbiMismatch` from an earlier kernel. An archived 1.0 program runs beside it. | An old note |
| 5 | A thread with a frame larger than the guard page faults in that page, although the memory below it is mapped. | A target without stack probes |
| 5 | Two programs with the same Rust code keep different sums across at least 50 switches each. Rust code rounds to nearest beside threads with other modes. | No save and load, or one register or `MXCSR` left out |
| 5 | Host tests of the packer: a note that is missing, older, newer, doubled, or cut off at each byte | A packer that takes any note the kernel takes |

The hook can also end one thread alone. No release kernel has it.

**What emulation cannot show.** QEMU 11.1.2 ignores `EFER.FFXSR` and clears a base together with its
selector. So no test fails if the kernel leaves the bit set or does not write the bases. QEMU does
not raise `#XM`, accepts reserved bits in `MXCSR`, and does not keep the x87 pointers. The leaks on
AMD and `#XM` need a run under KVM.

**Checked for this record**, with QEMU 11.1.2 on an ARM64 Mac: a debug prototype of save and load,
without selectors and bases. It failed without the switch code and without the initial state.
`sched`, `shell`, and `https` passed with SSE in all 21 programs.

**Not checked**: everything else. Stops, waits, ownership, and teardown come from reading the code.

## Sources

- Intel, *Software Developer's Manual*, version 093: [volume
  1](https://cdrdv2-public.intel.com/825744/253665-sdm-vol-1.pdf), 11.6.6; [volume
  2](https://cdrdv2-public.intel.com/929352/325383-093-sdm-vol-2abcd.pdf), `FXSAVE`, `FXRSTOR`,
  `FNINIT`; [volume 3A](https://cdrdv2-public.intel.com/929359/253668-093-sdm-vol-3a.pdf), 2.5,
  3.4.4, 16.1.3.
- AMD, *Architecture Programmer's Manual*, volume 5, 26569, revision 3.16, the same instructions.
- [System V ABI for x86-64](https://gitlab.com/x86-psABIs/x86-64-ABI), [*ELF Handling For
  Thread-Local Storage*](https://www.akkadia.org/drepper/tls.pdf), and the [Arm
  ABI](https://github.com/ARM-software/abi-aa).
- Rust, [custom targets](https://doc.rust-lang.org/nightly/rustc/targets/custom.html).

This record replaces the ban on vector state and the single thread of [ADR
0034](0034-architecture-boundary-and-kernel-execution.md). It adds to ADRs 0044, 0045, 0046, 0047,
and 0050.
