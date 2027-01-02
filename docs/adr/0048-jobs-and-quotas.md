# ADR 0048: Jobs and quotas

- Status: accepted
- Date: 2026-12-28

## Decision and scope

Every process belongs to one job. Everything the kernel allocates for a program is
charged to a job, and to every job above it, before the operation takes effect. A job
that reaches a limit gets a typed error, and the operation has no effect. Killing a job
ends every process in it.

| Part | Built by | Needs first |
| --- | --- | --- |
| Jobs, charges, limits, kill, policy, classes, growth of the fixed tables | Jobs and quotas, Service boundary stage | Threads, messages, wait sets, several CPUs, process control |
| Handler for a job without memory | The same work | Fault ports of [ADR 0050](0050-exceptions-and-foreign-execution.md) |
| Limit on pinned memory | The same work | Pins of device access |
| Charges for copied pages and pages from a pager | Copy-on-write and file-backed paging, Service boundary stage | This work |
| Warning before memory runs out, swap | Memory pressure and swap, Linux and Server stage | The paging work |

The kernel now stores a bounded job tree (depth 1 to 8) alongside `JobLimits`
and `JobInfo` records, while tight limits return `Unsupported` until quota and
CPU enforcement land. The fixed
limits of the present kernel stay until quota enforcement is in place.
[ADR 0044](0044-kernel-abi-version-and-entry-library.md) defines `Handle`, "no effect",
records, and error ranges. [ADR 0045](0045-memory-objects-and-user-copy.md) defines the
stages of a call and the order of errors. [ADR 0049](0049-revocation-domains.md) defines
guards and quiescence.

## Terms

| Term | Meaning |
| --- | --- |
| Job | A kernel object that owns processes and child jobs, and has limits. Its kind has the number 20. |
| Subtree | A job with every job and process below it |
| Charge | Bytes that count against a job and every job above it |
| Room | What is left below the limit of a job and of every job above it |
| Supervisor | The first program. It starts the services. |

## Jobs

Jobs form a tree. The root is level 1, and a path holds at most eight jobs. This number
is a limit of this version and can rise. The kernel makes the root at boot and gives the
only handle to the supervisor. Until a supervisor exists, the kernel puts every program
it starts into the root job, so present programs meet no new limit.

A process belongs to one job from its creation to its end. `spawn` puts the child into
the job of its caller. `process_create` of [ADR 0063](0063-delegated-process-control.md)
names the job by a handle, and 0 means the caller's own. The end of the job also ends a
process that was created to outlive its handles. The first version has no call that
moves a job to another parent.

| Right on a job | Allows |
| --- | --- |
| `READ` | `job_info`, and waiting for its end |
| `WRITE` | Creating a process, a child job, or a memory object in it |
| `ADMIN` | Changing its limits, killing it, and binding its fault port |
| `DUPLICATE`, `TRANSFER` | As for every handle |

A job handle can travel in a message. A job refers only to the jobs above it and to a
fault port, and a port refers to no handle, so a queued job handle cannot be part of a
cycle. A supervisor does not give a program `ADMIN` on the program's own job.

Closing job handles never ends a job. A job without a handle can still be killed through
a job above it. The object goes when it has no handle, process, child, or charge left,
and no record that waits for audit, see ADR 0050. So "ended" does not mean that the use
is 0.

## What is charged

| Resource | Contains |
| --- | --- |
| Memory | Committed pages wherever their content is, page tables, and all kernel memory made for a program: objects, thread stacks, saved registers, handle slots, ranges, queued messages with their handles, and replies |
| Pinned memory | Bytes that a device can reach because a process of the job asked for the pin. Each pin counts, also for a page of another job. |

Kernel memory has no counter of its own. A leaked handle or thread uses up the memory of
its own job. The charge is the size of the block that the kernel allocated. Sizes are
not part of the ABI.

When swap is added, the memory limit of the root grows by its size. A separate limit on
resident memory can be added later.

### Who pays

**The job that is charged when an object is created pays for as long as the object
exists.** Who holds the handles does not matter.

| Memory | Job that pays |
| --- | --- |
| An object from a call that names no job | The job of the calling process |
| A memory object from `memory_create_in` | The job that the call names |
| A job object | The parent that the call names |
| A process with its address space, page tables, ranges, handle table, and threads | The job of that process, also when a loader fills it |
| A handle slot | The job of the process whose table it is in |
| Queued bytes and queued handles | The job of the channel |
| Lazy table of call IDs | The job of the caller's channel endpoint |
| Reply memory and reserved slots of `channel_call` | The job of the calling thread |
| The entries of a wait set | The job of the wait set |
| The state of a stopped thread, and the binding of a fault port | Part of the thread, and of the object that the port is bound to |
| A pin | The job of the process that asked for it |

One call can charge several jobs. `memory_create_in` charges the object to the named job and
the slot to the caller. The kernel makes both charges in one hold of the lock, or
neither. A channel call admits its request payload, call table and reply
backing together. [ADR 0072](0072-ipc-root-accounting.md) describes the
single-root implementation.

**Rules for services.** A client that creates its own channel pays for what waits in it,
and one that never reads fills only its own channel. The other direction hurts:

- A service pays for the queues of the channels that it creates, up to their limits. It
  counts them and keeps room for them and for its own replies, at every level where it
  shares a limit. Otherwise a sibling uses up that room first, and a client then stops
  the service with full queues.
- An object that a service creates and a client keeps stays on the bill of the service,
  also after the service was restarted. So the client supplies the object, or the
  service guards it with a domain of its own and revokes that.

A loader uses `memory_create_in` for the pages of a program. Otherwise the loader would
pay for every running program.

**Copy-on-write.** Whoever makes a copy-on-write child pays for every frame that only
the child still uses. No program can make another job pay twice for its own object. How
the kernel does this is an [open decision](#open-decisions).

### When a charge starts and ends

1. The kernel charges the whole amount, at the job and at every job above it, or at
   none.
2. It takes the frames or the kernel memory. If the machine has none, it returns the
   whole charge.
3. The operation takes effect.

Steps 1 and 2 are the check of resources in ADR 0045. Work that needs several holds of
the lock, such as clearing a large object, is charged first. The thread object owns that
charge and that memory until step 3. Ending the thread returns both.

A charge ends when the memory can be used again, after every CPU has dropped its old
translation and no device can reach the page. `close` and `unmap` wait for the CPUs, but
not for a device. A frame that a pin or somebody else still holds stays charged. ADR
0049 says what happens to the charge if the device is stuck.

An object that lost its last reference is linked into a kernel list through a field of
its own, so freeing needs no memory. If the thread that freed it is ended, a kernel
worker finishes the list.

**Locks.** The quota design protects job charges under the kernel lock of
ADR 0045. The current root-only IPC counter uses one atomic update
[under ADR 0072](0072-ipc-root-accounting.md). The kernel
heap grows only in step 2, before the allocator is called, and never from inside the
allocator. CPU time and scheduling values are not under that lock, because the timer
interrupt uses them.

## Limits

| Offset | Field of `JobLimits`, 32 bytes | Size | Values |
| --- | --- | --- | --- |
| 0 | memory in bytes | `u64` | All ones means no limit of its own |
| 8 | pinned memory in bytes | `u64` | All ones means no limit of its own. 0 allows no pin. |
| 16 | CPU weight | `u32` | 1 to 10,000. 100 is normal. |
| 20 | CPU limit, in thousandths of one CPU | `u32` | 1 or more. All ones means none. |
| 24 | highest class | `u32` | 1 idle, 2 background, 3 fair, 4 latency |
| 28 | latency share, in thousandths of one CPU | `u32` | 0 gives none |

A new charge never passes a limit. The limits of the children may add up to more than
the limit of the parent, because a charge must fit at every level. A value above that of
the parent is accepted, and the strictest value on the path to the root applies. A
latency share above the CPU limit has no more effect than the limit.

A limit is not a promise. If the children's limits add up to more than the parent's, one
child can use up the parent, and its siblings then get `QuotaExceeded`. **Siblings do
not notice each other only where the limits fit at every level up to the root.** The
supervisor puts everything except the core services under one job with a limit that
leaves enough for them.

Lowering a limit below the present use takes nothing away. New charges fail until enough
was freed. The root starts with all usable memory less the kernel's reserve, weight 100,
no CPU limit, class latency, and a latency share below the whole machine.

### CPU time

Jobs share the CPU by weight among the children of one parent that want to run. A CPU
limit holds over a short period. A job that has used it up waits, but only when a thread
is about to return to user mode, so a waiting thread holds no lock and no turn in a file
as defined in ADR 0045. Kernel work that needs several holds can give up the CPU between
two of them, but the limit does not hold it back there. What a job uses beyond its limit
is a debt. Its threads return to user mode only when later periods have paid it.

| Class | Rule |
| --- | --- |
| Latency | Runs before every other class until the latency share is used, and then counts as fair. All jobs together never get the whole machine this way, whatever `job_set` sets, so fair threads always go on. |
| Fair | The normal class |
| Background | Shares with fair threads at a small part of their weight, so it never stops completely |
| Idle | Runs only when no other thread can |

A thread starts as fair, or in the highest class of its job if that is lower. If the
highest class is lowered, running threads are held to it, and their own setting stays.
Kernel work for a job counts as its CPU time. That includes what a worker does to end
the job or to withdraw a domain that the job pays for. The worker runs in the fair class
and finishes this work also beyond the limit. If the job has ended, only the jobs above
it still pay the debt. The length of the period, the time slice, the part that is kept
for fair threads, the weight of background threads, and that of threads beside child
jobs are not part of the ABI. There is no promise of hard real time.

### Policy

A policy is a set of bits, fixed when the job is created. A child cannot have a bit that
its parent lacks. The root has all of them.

| Bit | Allows a process of the job |
| --- | --- |
| 0 | To create `EXECUTE` with `memory_create` or `memory_create_in` |
| 1 | To create a process for foreign execution, see ADR 0050 |
| 2 | Nothing. Certain operations on objects that this job pays for are recorded, see [ADR 0053](0053-event-log-and-audit.md). |
| 3 | To use the last places of the audit queue. Only for jobs whose processes do recovery alone. How the kernel tells recovery apart is open until the audit work, see ADR 0053. |
| 4 | To read the wall clock, see ADR 0061. |

For the bits 0, 1, and 3 the bit of the **calling** process counts. A loader has bit 0, so the programs it starts
do not need it for their own code. A language runtime that generates code needs a job
with the bit. Handles that already carry `EXECUTE` keep working. A program of version
1.0 cannot name `EXECUTE`, so nothing changes for it.

## Calls and records

| Call | Arguments | Right | Result |
| --- | --- | --- | --- |
| `job_create` | parent, pointer to `JobLimits`, policy `u32` | `WRITE` | Handle with all five rights |
| `job_set` | job, pointer to `JobLimits` | `ADMIN` | 0 |
| `job_info` | job, pointer to `JobInfo` | `READ` | 0 |
| `job_kill` | job | `ADMIN` | 0 |
| `memory_create_in` | job, size `u64`, rights `u32`, flags `u32`, which is 0 | `WRITE` | Handle |
| `thread_set_class` | thread, class `u32` | `WRITE` | 0 |

| Offset | Field of `JobInfo`, 72 bytes | Size |
| --- | --- | --- |
| 0 | limits | `JobLimits` |
| 32 | memory charged to the subtree, in bytes | `u64` |
| 40 | pinned memory of the subtree, in bytes | `u64` |
| 48 | CPU time used by the subtree, in nanoseconds | `u64` |
| 56 | state: 1 open, 2 ending, 3 ended | `u32` |
| 60 | policy | `u32` |
| 64 | processes in the subtree that have not ended | `u32` |
| 68 | reserved | `u32` |

If several rows apply, the call returns the first. None of these results has an effect.
Pointers follow ADR 0045.

| Failure | Result |
| --- | --- |
| A handle is stale, dead, of the wrong kind, or lacks the right | `InvalidHandle`, `Revoked`, `WrongKind`, `AccessDenied` |
| An unknown policy bit, class, right, or flag, a bad size, a bad pointer, or a value outside the table of `JobLimits` | `InvalidArgument` |
| A policy bit that the parent lacks, `EXECUTE` without the policy, or `thread_set_class` above the highest class on the thread's path | `AccessDenied` |
| `job_create` or `memory_create_in` in a job that was killed, or `thread_set_class` on a thread that has ended | `NotFound` |
| `job_create` below the eighth level | `Unsupported` |
| A charge does not fit | `QuotaExceeded`, error code 26 |
| No memory in the machine, or a handle table at its largest size | `OutOfMemory` |
| `job_create` with a policy bit, or a `job_set` that raises a value, that has to be recorded, and there is no room for the record | `AuditUnavailable`, see [ADR 0053](0053-event-log-and-audit.md) |

`job_set`, `job_info`, and `job_kill` need no memory and work on an ended job.

### `QuotaExceeded` in other calls

It means that a job limit refused a charge. `OutOfMemory` means that the machine or a
fixed limit did. Freeing something in the job can help only against the first. In each
row below, `QuotaExceeded` comes just before `OutOfMemory`.

| Call | The charge that can fail |
| --- | --- |
| `memory_create`, `channel_create`, and `address_space_self` | The object and its slot |
| `address_space_map`, `reserve`, `protect`, `unmap` | Records for ranges and page tables, at the job of the address space |
| `channel_send`, and `channel_call` before its request is queued | The message, at the job of the **channel**, and the reply memory of a call |
| `duplicate`, and `channel_receive` | Slots for the handles. A message stays queued. |
| Any call whose output buffer is a page that must be copied first | That page. It extends the row on copy-on-write under "Absent pages" in ADR 0045. |

After `channel_call` has queued its request, the result stays `OutcomeUnknown`. An **old
call** is one made with the trap and a number of version 1. It returns `OutOfMemory`
instead, because a program built for 1.0 would show code 26 as `InvalidArgument`. A call
that is kept after the break, such as `duplicate`, returns the new code when it comes
through the entry library.

These need no charge, so a job at its limit can clean up: `close`, `exit`, unmap of
whole ranges, `handle_replace` in the same slot, `domain_revoke`, `job_kill`, `job_set`,
and receiving and answering a fault. The output of a receive must then be in pages that
the handler has written before, because a page that must be copied first needs a charge.

## Killing a job

`job_kill` sets a mark on the job in one hold of the lock and returns 0. It does not
wait, and a second kill returns 0 too. If the caller is in the subtree, the call never
returns.

1. From the mark on, nothing new can be created in the subtree, and no call of its
   threads takes effect. A thread can still run in user mode on its CPU until step 2.
2. The job object owns the rest of the work. A kernel worker stops the threads on every
   CPU, ends the processes, and closes their handles. It goes on if the caller ends.
3. The job is ended when all threads have stopped, and the handle tables and address
   spaces of its processes are gone. It does not wait for objects that others still
   hold, or for a device that does not let go of a page.

**Operations that take several holds.** The hold in which the operation takes effect
checks again the marks of the caller's job and of the job it creates in. If one is set,
the kernel returns every page and charge. Old file calls whose device work has begun
follow ADR 0045, so the disk can still change after the mark.

A prepared change to a mapping belongs to the address space, not to the caller. If only
the caller's job is killed, the change finishes. If the job of the address space is
killed before the change is complete, the change is given up, and a caller in another
job gets `NotFound`. The teardown of the process frees what the change wrote, see ADR
0063. Threads of the killed job may have used such a page before they stopped, which is
an exception to the no-effect rule of ADR 0044.

| Race | Result |
| --- | --- |
| A process, child job, or memory object is created in the job | Before the mark, it exists. A process or child job is then ended with the subtree. After the mark, or while pages are still being cleared, `NotFound` and no effect. |
| A loader fills a stopped process of the job | The process ends. The loader's next call on it returns `NotFound`, and so does a map that is not finished. |
| A thread of the subtree waits | The wait ends, and the call never returns. A message it had queued stays. |
| A handler works on a fault of a thread | The kill wins, see ADR 0050. |

**What a kill frees.** It frees everything that only the subtree held. What a process
outside still holds stays, charged to the ended job and to the jobs above it. Such an
object can still take new charges within the limits, so a channel that connects two
other programs keeps working. A supervisor that wants this memory back also revokes the
domain of the grants, see ADR 0049.

## When a job runs out of memory

A system call returns `QuotaExceeded`, and the program decides. A thread can also need
memory without a call, when it writes to a page that must be copied first. The kernel
then reports a memory access fault, with one cause for a job without room and another
for a machine without memory. The fault goes to the port of the thread, of the process,
and then of each job outward. A foreign process has only its own port. A handler ends
something or raises a limit, and then resumes the thread, which tries the page again.
Raising a limit can be refused for lack of room for its audit record, see ADR 0053. Then
the handler ends something. If
nobody handles the fault, the process ends. No other mechanism exists for this.

A handler must have its own memory limit, outside the limit it relieves, with room at
every level above. Its memory is resident, so it never waits for the memory that it is
trying to free. The kernel cannot check this. If the machine is out of memory, ending
something in one job may not help that job, so the handler reads the cause.

For a Linux environment, one job limits CPU and memory as a whole. It has two child
jobs, one for the Linux service and one for the Linux programs, whose limits add up to
no more than the whole. The service creates the programs' memory with
`memory_create_in`. When that fails, or a program reports the fault, the service ends a
victim of its choice, waits for its end, and tries again. If the service does not
manage, the environment's manager uses `job_kill`. Programs outside are never a victim.

## Memory reserved in advance

| Path | Reserve |
| --- | --- |
| Interrupts, exceptions, context switches | State for each CPU, made when it starts. A device interrupt raises a count outside its object ([ADR 0060](0060-device-access-from-user-space.md#interrupts)). |
| A fault of a user thread | Report, registers, and links are part of the thread object. |
| Ending a thread, process, or job, and revocation | Links inside the objects. The workers exist from boot. |
| The kernel's own structures | Frames set aside at boot. No call for a program uses them. If they run out, kernel work stops before its next change, and the worker tries it again. |

## What becomes of the fixed limits

| Today | With jobs |
| --- | --- |
| 2,048 object slots, 128 address spaces | Memory limits admission. |
| 256 ranges per space | Memory limits admission. |
| 1,024 handles per table | The handle format allows 65,536 slots. |
| 32 user threads, 16 in a process | Each thread brings its own kernel stack. |
| 4 MiB kernel heap, list of 1,024 free frames | The list is sized at boot. [ADR 0069](0069-kernel-heap-backing.md) implements capped heap growth and records the remaining reclamation work. |
| Release lists of 18 and 72 entries | Replaced by the list that runs through the objects |
| 4 grants, 256 argument bytes, and 120 pages of a program | Go with `spawn` at the break |
| 4 messages, 8,192 bytes, 8 handles, 16 calls, 8 wait entries, 1,024 console bytes, 256 random bytes | Stay. They bound one call or one protocol. |

[ADR 0067](0067-root-job-accounting.md) defines the live arena slab charges.
Object identities keep their 16-bit place and generation.
[ADR 0068](0068-growing-handle-tables.md) defines handle backing and the
temporary cap. The final job quota admission step takes the cap to the
handle format limit. Installed handle slots stay until teardown.

## Changes to earlier records

- ADR 0044: this record adds nothing to the closed list of calls without a handle. Every
  call on that list that creates an object charges the job of the caller.
- ADR 0045: `memory_create_in`, the policy for `EXECUTE`, the quota result for a copied
  page in a call buffer, and the end of an unfinished change when the job of the address
  space is killed.
- [ADR 0046](0046-handles-and-messages.md): who pays for queued bytes, handles, and
  replies, and `QuotaExceeded` in the rows on memory and slots of every call.
- [Axiom design](../DESIGN.md), section 7: neighbors of a full job keep working only if
  their limits fit together.

## Alternatives

| Alternative | Why not |
| --- | --- |
| A counter for each kind of object | Each needs a limit that somebody must choose well. All of them are kernel memory. Linux also counts kernel data in one [memory limit](https://docs.kernel.org/admin-guide/cgroup-v2.html). |
| The sender pays for a queued message | A client that does not read would use up the service's memory. |
| The charge moves with the object | The receiver could be forced over its limit by a gift. |
| Child limits must add up to the limit of the parent | A sibling could not use what is free. Linux allows limits that add up to more. |
| Processes move between jobs | Each of its charges would have to move too, and the move could fail halfway. |
| Policy bits that can change | Every check would race with the change. [Zircon](https://fuchsia.dev/reference/syscalls/job_set_policy) sets policies only on an empty job. |

## Consequences

- Kernel memory cannot be swapped, so the limits below the root must leave room for it.
- A send can fail because the job of the channel is full. A service treats that like a
  queue that does not drain.
- Between their first release and this work, programs of version 1.n could create
  `EXECUTE` freely. Those that need it then need a job that allows it.

## Open decisions

| Decision | Owner | Deadline |
| --- | --- | --- |
| How copy-on-write frames, pages from a pager, and shared file pages are charged. Three cases must hold. A child made from a read-only handle does not make the parent's job pay for a second copy. A child that keeps the frames of an ended parent pays for them. One client that maps a large file does not use up the filesystem service's limit. This includes whether a Linux `fork` fails at once or a program ends later. | Paging work | Before the freeze |
| A warning before a limit is reached | Memory pressure work | With that work, as an addition |
| The right to mark an address space resident | Paging work | Before the freeze |
| The CPU numbers that are not part of the ABI, and the size of the reserve | Jobs work, from measurements | With its tests |
| Native programs that outlive the environment that started them: a separate job from the start, or a call that moves a job | Environment manager record | Before that work |

## Invariants, tests, and evidence

[Invariants](../invariants.md) that change: H5, O2, O3, O5, and S7, because fixed sizes
go. X2 and X4 for queued messages. F6 for the list of free frames. P4, A4, A5, and A6
for the growing heap and the place of charges in the lock order. I1 and I3 for CPU time
in the timer interrupt. U9 for teardown. R3 and R5 for `spawn`. S1 and S3 for classes.

Each row of the failure and race tables gets a test, on four CPUs where it is a race,
with object, frame, and charge counts back at the start. The table lists what goes
beyond them.

| Test | Shows |
| --- | --- |
| A child job uses up memory with each of: pages, page tables, handles, threads, ranges, channels, messages, replies, wait-set entries, and pins, with limits that fit at every level | `QuotaExceeded` in the child only. The parent and a sibling go on. |
| The same with limits that add up to more than the parent's | A sibling gets `QuotaExceeded`, and nothing leaks |
| A write-only client fills queues of a service, up to their limits, while a sibling takes all that is left at the shared limit | With room kept at every level, the service still answers another client. Without it, the service gets `QuotaExceeded` and goes on when room comes back. |
| A client keeps objects that a service created. The service revokes their domain. | The use of the service returns to the start |
| 50 rounds of killing a job with threads that wait, call, map, clear a large object, and fault | Counts return to the start |
| A port made inside a job is bound to that job, and all handles are closed | Both objects go |
| Two programs talk over a channel that a killed job created | It keeps working |
| A process holds 1,000 handles, and a job at its limit cleans up | Works |
| A loader maps pages in several holds into a process of another job. In between, the job of the process is killed, and in a second run the job of the loader. | `NotFound`, and all charges are back. In the second run the map is complete. |
| A process unmaps and closes a buffer whose pin is stuck | Both calls return, and the frame is not used again |
| Jobs with different weights, limits, and classes, and a latency thread that never sleeps, on one and four CPUs | Shares within a stated error, and fair threads go on |
| A job with a small CPU limit makes and revokes domains in a loop, or makes one long call | The worker's time counts for the job, and it pays the debt before its threads run again |
| The root sets the largest latency share, and latency threads never sleep | Fair threads go on |
| An environment runs out of memory, by a call and by a page that a test hook leaves without memory | The service ends one program, and the others go on. Without a handler, only the process that needed the page ends. |
| Archived 1.0 programs in the root job | Unchanged results |

A compile check confirmed the record sizes and offsets. Nothing else here has been built
or run.
