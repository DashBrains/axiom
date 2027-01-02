# ADR 0050: Exceptions and foreign execution

- Status: accepted
- Date: 2026-12-28, completed 2026-12-30

## Decision and scope

When a thread faults, it stops, and its state stays in memory that was reserved when the thread was
created. One handler at a time receives a report with a ticket. The first valid answer to the ticket
decides, and every other answer changes nothing. If the route runs out of open ports, the process ends.
Native programs get no Unix signals.

A process for foreign execution uses the same ports and tickets for its system calls. It is bound to
one port, and nothing it does reaches the native interface. The Linux service uses this. This record
also fixes the exit record and the error `AuditUnavailable`.

| Part | State |
| --- | --- |
| The library `kernel/fault-port/` with the states of stopped threads, the order at a port, the way outward, and the count of tickets | Used by the kernel and tested on the host. |
| The [x86-64 entry](#the-x86-64-entry) with rules E1 to E12, including the per-CPU `syscall` entry and the final look after port work | Decided here and built. The cases `exceptions`, `tickets`, `tickets-negative`, `cpu-start`, and `cpu-start-late` check it. |
| Fault ports for native threads and processes, reports, tickets, and the readable and closed conditions | Built on x86-64 in ABI 1.22. |
| Address spaces with their own bounds and table charge | Built for x86-64 test kernels. The native ABI still uses its 1 GiB window. |
| Foreign processes with `int 0x80` and `syscall`, start reports, and answer 3 | Built on x86-64 in ABI 1.24. Native `syscall` reports class 3 naming its two opcode bytes. |
| Foreign memory copies | Built on x86-64 in ABI 1.25. |
| Stop requests | Implemented on x86-64 in ABI 1.26. |
| `process_exit_info` | Built in ABI 1.20 with [ADR 0063](0063-delegated-process-control.md). |
| Fault ports for jobs, causes 4 and 5, the policy for foreign execution. Guards on ports and bindings, `Revoked` | Later, with jobs and quotas ([ADR 0048](0048-jobs-and-quotas.md)), and with revocation domains ([ADR 0049](0049-revocation-domains.md)) |
| `AuditUnavailable` | Later, with the audit service ([ADR 0053](0053-event-log-and-audit.md)) |
| Vector registers of a stopped thread | Later, with the first program that needs them, see [below](#what-stays-open-for-the-linux-service) |
| All of this on ARM64 | Later, with ARM64 user mode |

### Changed since the first version

The decisions stay. These points were wrong or open, and the text below has the new form.

| Point | Before | Now |
| --- | --- | --- |
| `fault_stop` | Its wait ended early when the binding or the thread ended, and the receiver was checked first afterward. | It only waits until one CPU has entered the kernel, which is short. Then it looks at the port that it found first, and not at the handle again. |
| A refused register value | Found before the ticket was looked at | Found after it, because the limits are those of the stopped process |
| End of a process whose fault nobody answers | "Always works" | Somebody needs a handle, until jobs exist. |
| `rip` and `pc` in an answer | Below the end of the lower half, or in a native process also the end | At most the end that `address_space_info` shows, for every process |
| Start of a foreign range | 0x10000 or lower | 0x10000 |
| The stack for a debug trap | The reason was a trap that `mov ss` delays into the kernel. | A program cannot cause that trap, see [the entry](#the-x86-64-entry). The stack stays, and the thread leaves it before it can wait. |
| The `syscall` entry | Whether it uses `gs` was open. | It does not. Each CPU has an entry of its own. |

## Terms

| Term | Meaning |
| --- | --- |
| Fault port | A kernel object that hands out reports of stopped threads. Its kind has the number 22. |
| Ticket | One delivery's opaque nonzero `u64`. The sequence runs from 1 through 2^54 - 1 and starts over only at reboot. After the last ticket, a receive with a report waiting returns `OutOfMemory` and leaves the report in line. |
| Serving process | The process that holds the receiver of a foreign process's port, such as the Linux service |
| Request | The mark on a thread that `fault_stop` asked for a report |

Programs must treat ticket bits as opaque. The global sequence lets a service
infer how many reports the kernel delivered between two of its own. Revisit
this exposure when jobs separate environments.

## Fault ports

`fault_port_create` returns the **receiver**, the one handle with `READ`. It has all four rights.

| Right on a port | Allows |
| --- | --- |
| `READ` | Receiving reports, everything that takes a ticket, and the condition readable |
| `WRITE` | Binding the port, creating a foreign process on it, and the condition closed |
| `DUPLICATE` | Copies without `READ` |
| `TRANSFER` | Sending or installing a copy without `READ` |

**The receiver never leaves its process.** A copy that asks for `READ`, and a move of the receiver,
return `AccessDenied`, in a message and in `process_install`. A service makes its port itself and
gives its launcher a copy with `WRITE`. A port refers to no handle, so a queued one cannot be part
of a cycle. The label of a port in `HandleInfo` is 0.

**A port is closed for good** when the receiver is closed, or in the hold that ends its process.
Losing `READ` by a future `handle_replace` or losing a receiver to revocation also closes it.

`object_wait` and wait sets have two of the conditions of
[ADR 0061](0061-atomic-waits-wait-sets-timers-and-clocks.md#conditions) for a port: 1, readable, while
a report waits, and 4, closed, once the reaper has moved away all reports. Other conditions on a fault port return `Unsupported`.

### Binding

`fault_bind` binds a port to a thread, a process, or later a job. Each has at most one binding. The
value 0 for the port removes the binding, also if there is none. The value 0 for the target means
the caller's own process. A target can be created and not started, so a creator binds a port before
the first instruction. The target holds the number of the port and no reference to it. So a binding
needs no memory, keeps no port alive, and ends when its port closes or its target ends.

A binding carries the guards of both handles. If one is dead, it counts as none from that moment.
**A ticket is good only as long as the binding that delivered it.** A process can change its own
binding, so a manager that must see every unhandled fault binds the job.

**`ADMIN` on a process is control over its code**, because whoever binds a port there answers its
faults with any registers. A supervisor that passes on a handle to end the program passes this on too.

### Who gets a fault

The kernel goes outward once: the thread, its process, later its job and each job above. It takes
the next one that has an open port. If a handler passes the fault on, or the binding ends, the
kernel goes on outward from the level at which the thread stands, and never starts again. So a
thread does not see a port that is bound at its level later, and a restarted handler gets only new
faults. **If no open port is left, a native process ends with reason 2, faulted. A foreign one ends
with reason 5**, also for its own fault, system call, or start.

A thread's own fault skips one port, the last on which the thread called `fault_receive` with the
result 0 or `Busy`. Otherwise a handler that faults would wait for itself. A handler thread calls it
once before it binds the port, so that its first fault is covered.

A foreign process has only the port it was created with. The kernel has no timeout for a handler,
because a slow one and a hung one look the same. A thread whose fault nobody answers stays stopped
until its process is ended from outside. Whoever has a handle to it can do that, and later its job.

A page fault in a changing range waits when the final permissions allow the access.
Otherwise it reports cause 2, also when the change is an unmap.

### When a port closes

The hold that closes it marks the port and puts it on the list of the reaper, which has a reference
to it until its work is done. From this moment every ticket and binding of the port is void, because
each use looks at the mark. So a new port can be bound at once.

**The reaper goes by where a thread stands**, and not by the binding, which can name another port by
then. A stopped thread records its port and its level. The port has a list of the threads that stand
at it and one of its foreign processes, with the links in their records. Each step takes one process
from these lists. A foreign one ends with reason 5, also if none of its threads has started. In a
native one, every thread that stands at this port goes outward. When both lists are empty, the reaper
tells those who wait for closed. The work goes on if the closer ends.

**The lists have only live threads, and processes that have not ended.** The hold that ends a process
takes it and all its threads off the lists of their ports, and answer 3 does so for its thread. It does
not wait until they run. A thread looks at its mark in the hold in which it would join a port, so none
joins afterward.

**A thread is moved outward while it sleeps.** `fault_answer` with pass on, `fault_bind` with the port
0, and the step of the reaper do it in their own hold. When a call for a thread or a process returns,
the report is at the next port, or the process has ended. `fault_bind` moves every thread that stands
at the level of the binding, also one at a port there that has closed and that the reaper has not
reached.

A moved thread joins its next port at the end. Threads of one process at one port move in its order.
Between two ports none is promised. Such a hold moves at most the 16 threads of one process, and for
each it looks at two levels, and at ten with jobs. It ends the process at most once, and wakes the
waiters of a port only when that port becomes readable.

A job can have many processes. So for a job, the hold of `fault_bind` only ends the binding, and the
reaper moves the threads of one process in each hold, as for a closed port. A binding of a job will
have a number, so that no ticket becomes good again when the same port is bound there once more.

**When a process ends**, its ports count as closed from that hold, because each use looks at the
state of the receiver's process too. The reaper marks them before step 3 of [the
end](0063-delegated-process-control.md#the-end-of-a-process). When a live foreign process then ends
in teardown after its fault port has already closed, reason 5 wins over reason 3, while any reason
recorded earlier stays. **The process settles only after each
foreign process that was created on its ports has settled.** So a new instance of a service that waits
for this never meets a running program of the old one. "Ended" would be too early, because a thread on
another CPU can still run then.

**The serving process has a count for this, and the record of each foreign process has the number of
its serving process.** The second hold of `process_create`, after its new check that the port is open,
writes the number and adds one. The hold that settles the foreign process takes it off. So a creation
that fails earlier has added nothing, and one that is dropped later takes its part back when it
settles.

The number is no reference, and it cannot go stale. With a count above 0 the serving process has not
settled, so its threads or the reaper hold it. The count also covers a port that closed earlier, which
may be gone. After the end of the serving process it can only fall, because all its ports count as
closed.

The hold that takes the memory of an ended process away puts the process back on the list of the reaper
only if the count is 0. Otherwise the last foreign process puts it there when it settles. So a process
that waits to settle is on the list exactly if its count is 0. No circle can form, because a foreign
process has no handle and serves nobody.

### Finding a delivered report

Each fault port has a tree of its delivered reports. Its root and every child
link name a thread by its full object identity. Each thread reserves two
child links with its fault record. The tree uses successive bits of the
ticket, starting at the low end, to choose a branch. Consecutive tickets use
both branches, and any lookup visits at most 55 records in the tree. An arena
scan would cost one visit per thread. A table that allocates when a report
arrives would make delivery depend on free memory.

With `OBJECTS` held, delivery marks the report and links it into the tree.
Resume, pass, unbind, and end unlink the old ticket before the record can
leave the port or be freed. A closed receiver or ended receiver process makes
lookups fail immediately. The reaper removes the remaining links as it moves
or ends those threads. Port and handle checks keep their existing order.
The ticket number carries no object place.

## Reports

`FaultReport`, 72 bytes:

| Offset | Field | Size | Meaning |
| --- | --- | --- | --- |
| 0 | ticket | `u64` | |
| 8 | process | `u64` | The label of [ADR 0046](0046-handles-and-messages.md) |
| 16 | thread | `u64` | Label of the thread, from the same count. `handle_info` gives it for a thread handle. |
| 24 | address | `u64` | The address of a failed memory access, if flag 1 is set |
| 32 | instruction | `u64` | Where the thread continues if nothing is changed |
| 40 | detail | `u64` | Cause as the architecture reports it, for events 1 and 2, otherwise 0 |
| 48 | event | `u32` | 1 fault, 2 system call, 3 start, 4 stopped |
| 52 | class | `u32` | For event 1, otherwise 0 |
| 56 | cause | `u32` | For class 1, otherwise 0 |
| 60 | access | `u32` | 0 unknown, 1 read, 2 write, 4 execute |
| 64 | flags | `u32` | 1 address is valid, 2 the process is foreign, 4 this report satisfies a request |
| 68 | reserved | `u32` | 0 |

The classes are those of [ADR 0047](0047-kernel-architecture-interface.md): 1 memory access, 2
protection (a rule of the CPU other than the page tables), 3 invalid instruction, 4 unavailable
execution state, 5 arithmetic, 6 debug, 7 alignment, and 8 other.

| Cause of a memory access fault | Value | What resuming does |
| --- | --- | --- |
| No mapping at the address, also if it is reserved | 1 | Tries the instruction again |
| The mapping does not allow the access | 2 | The same |
| The page cannot be supplied, see ADR 0045 | 3 | Asks for the page again |
| The job that pays for the page has no room, see ADR 0048 | 4 | Asks for the memory again |
| The machine has no memory for the page | 5 | The same |

For a failed instruction, `instruction` is its own address, except that a native x86-64 `syscall`
fault names the two-byte `0f 05` opcode (the CPU return address minus two, without any prefix
bytes). After a system call it is the next one.
A breakpoint instruction is class 6, and its address follows the CPU: the next instruction on
x86-64, and the breakpoint itself on ARM64. On x86-64 the `detail` of a fault has the vector in the
lower 32 bits and the error code in the upper, and that of a system call is 0 for `syscall` and 1
for `int 0x80`. On ARM64 it is `ESR_EL1`.

## The calls

New calls have numbers from 112, after those of ADR 0063. None has a deadline. The numbers, the sizes,
the limits, and the two changed calls are provisional until the freeze. Each step that programs can
notice raises the minor version. The rules for tickets, for the marked stop, and for the route of a
trap are meant to stay.

| Call | Arguments | Right | Result |
| --- | --- | --- | --- |
| `fault_port_create` (112) | None | None | Handle |
| `fault_bind` (113) | target or 0, port or 0 | `ADMIN` on the target, `WRITE` on the port | 0 |
| `fault_receive` (114) | port, pointer to `FaultReport`, pointer to `Registers` or 0, its size `u32` | `READ` | 0 |
| `fault_answer` (115) | port, pointer to `FaultAnswer` | `READ` | 0 |
| `fault_memory_read` (116) | port, ticket, address in the stopped process, buffer, length `u32` | `READ` | 0 |
| `fault_memory_write` (117) | port, ticket, address in the stopped process, buffer, length `u32` | `READ` | 0 |
| `fault_stop` (118) | port, thread label `u64` | `READ` | 0 |
| `thread_create`, changed | A foreign process that is created **or running** | `WRITE` | Handle |
| `thread_start`, changed | a thread of a foreign process, pointer 0 | `ADMIN` | 0 |

`process_create` already has the field for the port. `fault_port_create`, and `fault_bind` with both
values 0, are on the closed list of calls without a handle in ADR 0044.

`fault_receive` never waits for a report. It can wait for a page of its output. Then it starts again
with the reports that wait at that moment, and returns `Busy` only if there is none.

`FaultAnswer`, 32 bytes:

| Offset | Field | Size | Accepted values |
| --- | --- | --- | --- |
| 0 | ticket | `u64` | |
| 8 | registers | `u64` | Pointer to `Registers`, or 0 to leave them unchanged |
| 16 | size | `u32` | The size of `Registers`, or 0 without a pointer |
| 20 | action | `u32` | 1 resume, 2 pass on (native threads only), 3 end this thread (foreign threads only) |
| 24 | reserved | `u64` | 0 |

`Registers` belongs to `abi::arch::<architecture>`. Every field is a `u64`.

| Architecture | Size | Fields in order |
| --- | --- | --- |
| x86-64 | 160 | `rax`, `rbx`, `rcx`, `rdx`, `rsi`, `rdi`, `rbp`, `rsp`, `r8` to `r15`, `rip`, `rflags`, `fs_base`, `gs_base` |
| ARM64 | 280 | `x0` to `x30`, `sp`, `pc`, `pstate`, `tpidr_el0` |

**The record grows only at its end.** The size says which form the caller means. A later kernel takes
every earlier size, and leaves the fields behind it unchanged in an answer.

### Changing registers

| Field | Rule for an answer |
| --- | --- |
| `rip`, `pc` | At most the end of the range that `address_space_info` shows. The end itself is where an instruction at the last mapped byte leads. Nothing can be mapped there, so running it is a fault. `pc` is a multiple of 4. |
| `fs_base`, `gs_base` | 0, or any address below that end |
| `rsp`, `sp`, `tpidr_el0`, and the general registers | Any value |
| `rflags` | The program owns CF, PF, AF, ZF, SF, TF, DF, OF, AC, and ID. The kernel owns the rest. |
| `pstate` | The program owns N, Z, C, and V. Whether it owns more is open until ARM64 programs run. |

The kernel reports fixed values in the bits that it owns, so a new thread shows 0x202 in `rflags`
and 0 in `pstate`. It ignores what an answer has there and supplies the right values on each return.
So the registers of another thread, or those that a Linux signal frame saved, are a valid answer. Any
other wrong value is refused, and the ticket stays valid.

**One report is no valid answer itself.** After a jump to an address above the end, `rip` has that
address. Such a thread can be resumed without registers, and then faults again, or with another `rip`.

`fs_base` and `gs_base` are the values that the kernel keeps for the thread, not what the CPU has. A
program that loads a selector changes a base only until its thread next leaves the CPU or stops.

### Failures

The rows follow the [stages of a
call](0045-memory-objects-and-user-copy.md#the-stages-of-a-call). The first row that applies wins. A
call that waited for a page checks everything again in this order. None has an effect, except that
`Busy` can change the port that a fault skips, and [one order](#stopping-a-running-thread) of
`fault_stop`. A report that could not be delivered stays at the port.

| | Case | Result |
| --- | --- | --- |
| 1 | A handle is stale, dead, of the wrong kind, or lacks the right. `fault_bind` checks the target completely and then the port. | `InvalidHandle`, `Revoked`, `WrongKind`, `AccessDenied` |
| 2 | A length of 0 or above 8,192, an address and length that overflow, or two outputs that overlap. In `fault_receive`, a size of registers that this architecture never had, or not 0 without a pointer. `thread_start` with a pointer for a foreign thread. | `InvalidArgument` |
| 3 | `FaultAnswer` is outside the range, not mapped, not readable, or in device memory. Then: a page of it cannot be supplied. | `InvalidArgument`, `PageUnavailable` |
| 4 | An unknown action, a nonzero reserved field, a wrong size there, or registers together with action 2 or 3 | `InvalidArgument` |
| 5 | The registers of the answer, as row 3. Then: a `pc` that is not a multiple of 4 | `InvalidArgument`, `PageUnavailable` |
| 6 | The own buffer of a copy, or an output, is outside the range, not mapped, without the access, or in device memory. | `InvalidArgument` |
| 7 | The ticket is void, or this port did not deliver it. The label names no live foreign thread of this port, also if it has not started. The target of `fault_bind` has ended. | `NotFound` |
| 8 | Action 2 for a foreign thread. Action 3, or access to memory, for a native one. `fault_bind` with a foreign target. | `Unsupported` |
| 9 | A register value above the limit of the stopped process | `InvalidArgument` |
| 10 | `fault_bind` with a closed port. Then: a target that has a live binding already | `PeerClosed`, `AlreadyExists` |
| 11 | `fault_receive` without a waiting report | `Busy` |
| 12 | An address there that is outside the range of that process, not mapped, in device memory, or does not allow the access | `AccessDenied` |
| 13 | No room in a job, later: a new port, or a page of an output or of the stopped process that must be copied first | `QuotaExceeded` |
| 14 | No room for a new port or its handle, for such a page, or no ticket number left | `OutOfMemory` |
| 15 | A page of the own buffer, of an output, or of the stopped process cannot be supplied. | `PageUnavailable` |
| 16 | `fault_bind` of a port that has to be recorded, and there is no room for the record, later | `AuditUnavailable` |

So a copy looks at the ticket before it waits for a page. A ticket grants
no access through another port. One case is out of this order.
`fault_receive` finds that no ticket number is left only when it delivers,
so a page that cannot be supplied (row 15) comes first.

## The life of a stop

**A stop never fails for lack of memory.** The report, the registers, the port, the level, the links,
and the request of a thread are part of its record. The ticket and the two labels of the report are not
stored twice. The x86-64 record takes at most 264 bytes, including the
ticket-tree links. The kernel allocates it on the kernel heap with the
thread and frees it when the thread gives back its kernel stack slot. A stop allocates nothing.

A thread stops only at a trap from user mode or at the return to it. There it holds no lock, no turn,
and no unfinished change. It sleeps on its own kernel stack in the wait that all calls use, without a
deadline. Threads wait at a port in the order in which they came to it.

| Event | Created | Running | Waiting at a port | Delivered |
| --- | --- | --- | --- | --- |
| `thread_start`, foreign | **Running.** Its first turn is a start, as the next row says. | `AlreadyExists` | `AlreadyExists` | `AlreadyExists` |
| A fault, a foreign system call, or the start of a foreign thread | Cannot happen | **Waiting** at the first open port, with the report. If there is a request, also one that came while the thread was on its way here, the report has flag 4, and the request is over. No open port: **ended** with its process, reason 2 if native and 5 if foreign | Cannot happen | Cannot happen |
| The return to user mode with a request | Cannot happen | **Waiting**, with the event stopped and flag 4. The request is over. No open port: as above | Cannot happen | Cannot happen |
| `fault_receive` | | | The first in line: **delivered**, with a new ticket | |
| Answer 1, resume | | `NotFound` | `NotFound` | **Running.** With a request, the row on the return comes before its next instruction. |
| Answer 2, pass on, native | | `NotFound` | `NotFound` | **Waiting** at the next open port outward, with the same report. None is left: **ended** with its process, reason 2 |
| Answer 3, end, foreign | | `NotFound` | `NotFound` | **Ended.** The last live thread ends the process with reason 1 and code 0. |
| `fault_stop`, foreign | `NotFound` | Gets a request. A wait for a page or for the end of a change ends. A thread that is ready reports without running, and a new one has flag 4 in its start report. | Gets a request, and reports again when it is resumed, before its first instruction | The same |
| The binding ends: `fault_bind` with 0, the port closes, later a dead guard. Native | Nothing | Nothing. The next fault finds another port. | **Waiting** at the next open port outward, or **ended** with its process, reason 2 | The same. The ticket is void. |
| The port closes, later a dead guard. Foreign | **Ended**, reason 5 | **Ended**, reason 5 | **Ended**, reason 5 | **Ended**, reason 5. The ticket is void. |
| Its process ends for any other cause | **Ended** | **Ended** | **Ended** | **Ended.** The ticket is void. |
| A wait of the handler is cancelled, such as that of a copy for a page. Or the handler faults itself. | | | Stays | Stays. Any thread of the handler's process can still answer. The handler's own fault goes outward, past its port. If that ends its process, the port closes. |

Every call that names an ended thread returns `NotFound`. A `thread_start` directly after the port has
closed returns 0, as one directly before it does. The process then ends with reason 5.

### What the library returns

A new library, `kernel/fault-port/`, holds this table, the order at a port, the way outward, and the
count of tickets. It knows threads, processes, and ports only as numbers, and has no `unsafe` code.
**It finds a record by its number through a trait that the kernel implements.** So the links stay in
the records of the threads and processes, and the host tests implement the trait with arrays. Only the
library changes the state, the port, the level, the links, and the request in them. From the kernel it
learns the ports of the levels of a thread from the inside out, the port to skip, whether the process is
foreign, and whether the process of a port's receiver has ended. **A port is open if it has no mark and
that process has not ended.** Every operation asks this itself, so a port counts as closed in the time
before the reaper marks it. Only the step of the reaper needs the mark. **The kernel does what the
result says in the same hold.** Host tests run every event in every state.

What `thread_start` refuses is decided by the kernel's own state of the thread, as ADR 0063 says. The
library hears only of a start that takes place.

| Operation | Result |
| --- | --- |
| A thread stops, is passed on, or loses its port | `Wait`: the port at which it stands now, whether that became readable, and whether the report satisfies a request. If it does, the kernel sets flag 4 and clears its atomic copy of the request. `End`: the process ends with this reason, 2 or 5. |
| `fault_receive` | `Deliver`: the thread and the new ticket. `Empty`. `NoTicket`, after the last number |
| A look at a ticket, for an answer and in each round of a copy | `Held`: the thread, and whether it is foreign. `Void` |
| Answer 1 | Nothing. The kernel wakes the thread. A request stays with it. |
| Answer 3 | Nothing. The kernel stops the thread, and if it was the last live one, ends the process in the same hold. |
| The next thread of a process that stands at a port, or at a level | `Next`: the thread, in the order of its port. The kernel passes it to the first row and asks again. After `End` it does not, because the others are off the lists. `None` |
| `fault_stop` | `Asked`: whether the thread stands at a port. Only one that does not has a wait to end and a CPU to ask. `Void` |
| A step of the reaper for a closed port | `EndProcess`: a foreign process, reason 5. `Move`: a native process, whose threads the kernel then takes one by one with the row above for threads. `Done` |
| A port closes. A foreign process is created on a port. A process ends | Nothing. After the first, every look finds the port closed. The second puts the process on the list of its port. The third takes it and all its threads off the lists. |

### Which lock covers what

| Step | Protected by |
| --- | --- |
| The thread finds the port, stores report and registers, joins the port, makes it readable, and registers its wait. Its registers are on its own kernel stack already. | One hold of the kernel lock |
| `fault_receive` copies the report and makes the ticket. | One hold |
| `fault_answer` checks and stores the registers, takes the ticket away, and wakes the thread or moves it to the next port. | One hold |
| The thread takes the registers into its own frame. | One hold, its next round |
| It loads both bases, looks at its mark and at the request, and returns to user mode. | Interrupts off, no lock. The word is an atomic copy. The look comes last, see E12 [below](#the-x86-64-entry). |
| A copy from or to its memory | One hold for each round |
| A request, and which CPU claims the thread | One hold, with the scheduler lock inside it |
| The end of the binding | One hold marks a closed port. Then one hold for each process. `fault_bind` with 0 for a thread or a process needs one hold for all. |

**While the kernel lock is held, nobody** waits for a CPU, sleeps, allocates for a stop, prints, or
uses a user address. Only the thread itself writes to its frame. A ticket is void from the hold in
which the thread leaves the state delivered, or its binding ends. A copy that waits for a page
registers at three places, whichever page it waits for: the address space of the caller, that of the
stopped process, and the stopped thread. So it wakes up for each of them, and returns the first row
that applies.

An answer can come before the thread sleeps or before its CPU has let go of it. The wake flag and the
claim of ADR 0062 cover this as for every wait. So a resumed thread can go on without a switch, and
**it writes both bases itself.** The save area of a stopped thread is complete only when no CPU
claims the thread. A later call for vector registers waits for that first.

**The hold that comes first wins.** An answer before the end of the process lets the thread run until
the mark reaches it. The first reason to end stays in the exit record. The mark wins over a request and
a report. A copy whose ticket is gone writes nothing, so it never reaches a resumed thread.

## Foreign execution

### Creating the process

`process_create` of ADR 0063 creates a process for foreign execution if the request has a port with
`WRITE`. The choice is fixed for the life of the process. No mark in a program file makes it.

- The process has no handles in its own table, no entry library, and no start record.
- **Its range starts at 0x10000 and ends one page below the end of the lower half**, which is 2^46 on
  x86-64 and 2^47 on ARM64. `address_space_info` shows these two addresses. So the instruction after
  any system call has an address that an answer may contain. The upper half stays free, as ADR 0045
  says.
- The process that creates it needs the [permission](#limits-until-jobs-exist), otherwise the call
  returns `AccessDenied`.
- A closed port returns `PeerClosed`, and no process is created.

The serving process keeps `WRITE` on the process and its address space, and maps memory there with the
calls of ADR 0045. If somebody else creates the process, that one also creates and starts the first
thread, and then sends both handles. A process that has not started does not travel (ADR 0063). The
program stands at its start report meanwhile, and the service answers when it has mapped it.

On x86-64, foreign process creation, wide ranges, start reports, `int 0x80`
and `syscall` forwarding, action 3, and serving-process settlement are built
in ABI 1.24. ABI 1.25 adds ticketed memory copies. ABI 1.26 adds `fault_stop`.

### Threads

`thread_create` works for a foreign process also while it runs, because its threads are made by its
service and not by itself. `thread_start` takes the pointer 0, since there is nothing to state. The
thread itself keeps the mark that it is foreign, so this check stays the same when its process is gone.
The first start makes the process running. Every new thread first makes a report with the event start.
Its registers are 0, except for the fixed values above, and its vector state is the initial one. Deliver
the start report before the native stack preparation or a return to user mode. The serving process
answers with registers. Check their address fields against the stopped thread's own limits. For a `fork` or `clone` it uses those of the parent, with the
result changed.

A foreign thread ends with the answer 3. `thread_wait` shows it as exited with code 0. The exit code
of a foreign program is a matter of its service.

### System calls

A foreign `syscall` or `int 0x80` on x86-64, and `svc` with any number on ARM64, makes a report of a
system call. The registers are those that the CPU left after the instruction. The serving process
puts the result into them and resumes.

`sysenter` stays disabled, because it does not save where the program was. It arrives as event 1, as
does every other instruction that tries to enter the kernel. **The kernel checks the mode of the
process before it looks at a call number.**

A native process that uses `syscall`, before that is part of the native interface, gets a fault of
the class invalid instruction naming the two-byte `0f 05` opcode (the CPU return address minus two,
without any prefix bytes). `rcx` and `r11` stay as the CPU changed them. A foreign thread waits
inside the kernel only for a page or for the end of a change.

### Memory of the stopped process

`fault_memory_read` and `fault_memory_write` copy 1 to 8,192 bytes through a
ticket for a stopped foreign thread. The kernel uses its mapping of physical
memory and the loop of ADR 0045. Each round checks the receiver, both ranges for
overflow, the caller's buffer, the ticket and its binding, and the foreign
range with its permissions. A change in either space settles before the call
asks for an absent page or reports a page refusal. The caller registers in both
spaces and at the stopped thread before dropping the lock to wait. A refusal
in the other space wakes the call to retry. Each retry begins with the receiver check.

The write needs a mapping that allows writing, as a write by the program would. The same memory can be
mapped for execution at another address, so the write can change code that runs, and so can the
program. A mapping with a dead guard counts as not mapped from the mark on. In the own buffer that is
`InvalidArgument`, and in the stopped process `AccessDenied`. The copy first
reads the whole source into a kernel buffer protected by the object lock, then
writes the destination. Two mappings may alias with any offset. An error leaves
both ranges free of stores from the copy. The lock prevents page or permission
changes during the copy. Running threads can still read or write the same
memory. They can see part of a successful copy before it completes, and their
stores can interleave with it. A service reads an argument once and works with
the bytes it received.

### Stopping a running thread

`fault_stop` asks a foreign thread for a new report. After it returns 0, **the thread has made a
report since the request, or makes one before its next instruction in user mode.** Any report made
after the request satisfies it, also a fault or a system call that was on its way, and it has flag 4.
One such report satisfies all requests made before it. The request stays with the thread if the
caller ends.

1. One hold checks the receiver and finds the port and the thread. It sets the request, and an atomic
   copy beside the mark. It reads which CPU claims the thread. If the thread waits for a page or for
   the end of a change, that wait ends. A thread that nobody claims reports on its next
   kernel turn without executing a user instruction.
2. If another CPU claims the thread, the caller waits until **this CPU has confirmed**, without a
   lock. It raises the wanted number of that CPU, sends the nudge of [ADR
   0062](0062-several-cpus.md#taking-access-away), and spins with interrupts on until the done number
   has reached it. A CPU that answers is in the kernel, and by E12 it still looks for the request on
   its way back. A thread that moves to a third CPU passes the same look. On one CPU this step is empty.
3. A second hold looks at the port that the first one found, and not at the handle. If the port has
   closed or the thread has ended, the call returns `NotFound`, never 0. A sibling that replaces the
   handle and keeps `READ` meanwhile changes nothing.

**A foreign thread looks at its request in each hold in which it could begin to wait** for a page or a
change. So the loop that would wait again gives up, as it does for a mark. The thread goes to its
return, reports, and repeats the instruction when it is resumed. The x86-64 page-fault
path can wait for a mapping change today. Outside that wait, an absent page produces a
fault report directly. It can satisfy a stop request as any other fault can.

After `NotFound` from step 3 nobody can receive a new report of this thread, so the request has no
effect. One order can still be seen: another thread receives the report with flag 4, and then the
foreign thread or the port ends. ADR 0044 lists this exception.

The kernel promises nothing beyond the answer to that report. Another thread of the serving process
can receive and answer it before `fault_stop` returns, and the program then runs again. So the
serving process keeps a list of its threads that asked, and this rule, which the kernel does not check:
**a report that satisfies one or more requests is answered only when every thread whose request it
satisfies has agreed.** A single thread that asked can answer alone. A report from before a request,
without flag 4 or with flag 4 for an earlier one, follows its own rule, and the new one comes after it.

### Replacing the program

For `execve`, the serving process replaces the program while the calling thread is stopped. **One
thread of the service owns the answer to the calling thread, from before step 1 to the end of step
5.** Others can have copies with its ticket under way, but do not answer it.

1. It opens and checks the new program. A failure here is an ordinary error for the old program.
2. It stops every other thread of the process and ends it with action 3. Their tickets are now void.
3. It renews the ticket of the calling thread: `fault_stop`, and then an answer to the old ticket.
   The thread reports again without having run. Every answer and copy with the old ticket now fails,
   also one that waits for a page. Only the owner uses the new ticket.
4. It removes the old memory and maps the new program.
5. It resumes the calling thread with new registers.

A failure after step 2 ends the process, because the old program cannot go on.

## The x86-64 entry

These rules bind the kernel. "3A" and "2" are volumes of Intel's manual, version 093.

| | Rule | Source | State |
| --- | --- | --- | --- |
| E1 | **Every entry from ring 3 saves all general registers in one frame, and one path returns there.** A nudge or a device interrupt can be the entry that makes the report. In debug builds the common code checks that the frame lies in the kernel stack of the running thread. An NMI, a double fault, and a machine check are the exceptions. Their frame stays on an emergency stack (E9), and they never go back to ring 3. | | Built. An entry from ring 0 has the same frame. Entries from both rings share their code until the way back, so there is one form to check. |
| E2 | Every entry, **from any ring**, clears AC and DF before ordinary kernel code, because it can interrupt a stub that has not done so yet. Gate stubs load the flags with the constant 2 by `popfq` (gates clear TF, NT, and RF, and neither of these two); the `syscall` stub omits `popfq` because `IA32_FMASK` clears TF, IF, DF, IOPL, NT, RF, and AC before its first instruction (E3). `clac` raises `#UD` on a CPU without SMAP. Every gate is an interrupt gate, also that of `int 0x80`. The handler turns interrupts on for a call or a contained user fault, and off before stopping or returning. | 3A 7.12.1.3; 2 `CLAC` | Built. Calls and contained user faults turn interrupts on after their frames are safe on the thread stack. AC does no harm until SMAP is on. |
| E3 | The mask for `syscall` clears TF, IF, DF, IOPL, NT, RF, and AC. `syscall` clears only what the mask names, and `iretq` with NT set faults. `IA32_STAR` names the kernel's code segment, whose data segment follows it in the GDT. Its field for `sysretq` is 0. | 2 `SYSCALL`, `IRET` | Built, in `entry::set_registers`, when `CPUID` reports `SYSCALL` support. Without that support `EFER.SCE` stays cleared. |
| E4 | The kernel returns with `iretq`, never with `sysretq`. On Intel CPUs `sysretq` to an address that is not canonical faults in the kernel with the stack pointer of the user. | 3A 6.8.8; [Xen advisory 7](https://xenbits.xen.org/xsa/advisory-7.html) | Holds |
| E5 | All returns to ring 3, also the first one of a thread, use one `iretq`, and returns to ring 0 another one. A `#GP`, `#NP`, or `#SS` of the first ends the process with reason 2, also a foreign one, because its frame cannot be trusted. The handler knows its address. Any other exception of the first, and every one of the second, stays fatal. | 2 `IRET` | Built, see [below](#a-return-that-the-cpu-refuses). A new thread takes the same way after the last step of the switch to it. |
| E6 | The last page below the canonical end stays unmapped. A trap instruction there would save such an address. | 3A 6.8.8 | Holds, because the range is smaller |
| E7 | Each CPU sets `IA32_SYSENTER_CS` to 0, loads a null selector with `lldt`, and clears `DR7`. `sysenter` then faults on Intel. In 64-bit mode it is always invalid on AMD. | 2 `SYSENTER`, `LLDT` | Built, in `entry::set_registers`. |
| E8 | The breakpoint gate can be used from ring 3, and its handler looks at where it came from. | 3A 7.12.1.2 | Built. The fault has the class debug. The old `wait` shows 13, as it did when the gate refused ring 3. |
| E9 | An NMI, a double fault, a debug trap, and a machine check have stacks that do not depend on `rsp`, because the first instructions of the `syscall` entry run on the stack of the user. | 3A 6.8.8, 7.14.5 | Built |
| E10 | A handler on such a stack never waits. A debug trap from ring 3 copies its frame to the kernel stack of the thread first. One from ring 0 is fatal, also at the `iretq` of E5. The three others have a way out that leads only to ring 0. A return to ring 3 there is a panic. | 3A 7.14.5 | Built |
| E11 | No 32-bit code segment exists. So `syscall` never uses its second entry address. | 3A 6.8.8 | Holds |
| E12 | **The look at the mark and at the request is the last thing before the return.** Interrupts are off, and the work on the ports of [ADR 0062](0062-several-cpus.md#direct-ports) is over. From the look to `iretq` the CPU takes no lock and answers no other CPU. Otherwise it could confirm a stop there and still go back to the program. If it finds something, the return begins again afterward. | | Implemented for both the mark and the request at the return from every entry, after direct device port work. |

E9 needs one more stack of 20 KiB for each CPU beside the two of ADR 0062. The debug trap and the
machine check share it, which is safe because the handler of a machine check never returns. The kernel
turns machine checks on (`CR4.MCE`) on each CPU that has them, because the firmware does so only on the
first one. It recovers from none, so the gate only names one that comes. With them off, the CPU would shut
down without a report.

### A return that the CPU refuses

A fault at the `iretq` of E5 comes from ring 0, and its frame names that instruction. The kernel then
takes the address of the user from the frame that the CPU has refused, which still lies at the top of
the stack of the thread. The record of the fault gets this address, and never one of the kernel. The
thread cannot go back, so it stops in the handler, by the same look at its mark.

- Only `#GP`, `#NP`, and `#SS` say that the CPU has refused the frame. They have no emergency stack, so the
  thread can stop there. Every other exception is fatal.
- So a page fault there is fatal. The frame lies in mapped kernel memory and the descriptors in the GDT, so
  such a fault means that the kernel has lost one of them.
- Some CPUs load an address that is not canonical and fault at the next instruction. That is a fault of
  ring 3 with the same result.
- Only the CPU and the kernel decide what the `iretq` loads. A checked answer sets
  the general registers, the instruction address, and the user-owned flags. The
  resuming thread applies the answer to its own frame.

**No program can cause a debug trap from ring 0.** The CPU suppresses a single step after `mov ss` and
delays only a data breakpoint past the next instruction (3A 7.8.3), as in
[CVE-2018-8897](https://nvd.nist.gov/vuln/detail/CVE-2018-8897). No call reaches the debug registers.
**Work that gives them to programs has to handle this trap first**, because it is fatal.

### `syscall` without `swapgs`

The instruction changes no stack pointer and leaves no free register. **Each CPU has an entry stub of
its own, and its own address in `IA32_LSTAR`.** The stub knows its CPU, so it finds a small block in
memory by a fixed address. It stores the user's `rsp` there, loads the kernel stack, and builds the
same frame as E1. There are as many copies as the limit of CPUs, 8, from one source.

- The switch writes the top of the kernel stack into this block and into `RSP0` in one place.
- `EFER.SCE`, `IA32_STAR`, the mask, and the values of E7 are equal on all CPUs. `IA32_LSTAR` differs on
  purpose. One function sets them on each CPU, before ADR 0062 compares a new one with the boot CPU.
- Nothing that can interrupt the stub uses the block. Interrupts are off, and E9 has other stacks.
- `gs` stays with the program, and `str` stays the way to the data of a CPU. So no nested entry has to
  find out which base is loaded, and no load of a selector can break the kernel.
- **FSGSBASE stays off.** The kernel does not need it, QEMU's default CPU lacks it, and with it a
  program could change its bases without the kernel.
- The switch loads both bases of each thread instead of 0 for `gs`. The second one fits into the
  padding of the save area, so its size stays.

### What the emulator does not show

A person runs this list on a real Intel and a real AMD machine, and under KVM, with the test cases
below.

| Check | Why QEMU does not show it |
| --- | --- |
| The entry cases with SMAP on | The default CPU has no SMAP. |
| `mov ss` before each trap instruction, with TF set | [Older versions](https://patchew.org/QEMU/20240525113332.1404158-1-pbonzini@redhat.com/20240525113332.1404158-4-pbonzini@redhat.com) take a single step there, still in ring 3 and before the trap instruction. CPUs do not. |
| A jump, a return, and a stack access to an address that is not canonical, and a resume without a change afterward | QEMU raises [another vector](https://gitlab.com/qemu-project/qemu/-/work_items/4205) for the stack, and older versions a page fault for a return. AMD may save such an address, and then `iretq` can fault. |
| `sysenter`, and `gs` and `fs` after a program loads a null selector | Intel and AMD raise different faults, and AMD can keep the base. |
| `IA32_FMASK` without `DF` on `syscall` | QEMU 11.1.2 clears `DF` on `syscall` even when bit 10 is absent from `IA32_FMASK`. Real CPUs clear only the bits set in `IA32_FMASK`. `exceptions` reads `IA32_FMASK` directly to guard against a missing bit. |
| A `syscall` from ring 3 on a secondary CPU | Secondary CPUs do not schedule user threads yet. `cpu-start` verifies every secondary CPU's `IA32_STAR`, `IA32_FMASK`, and per-CPU `IA32_LSTAR`, and executes a controlled `syscall` probe on CPU 1 with an unmapped stack pointer, not ring-3 execution. |
| An NMI while the stub has the user's stack | Tests cannot place a hardware NMI there. `exceptions` injects `int 2` before the first instruction of `int 0x80` and of CPU 0's `syscall` stub (while `rsp` is still the user's). |
| A stop, an answer, and a copy on four CPUs | The order of memory accesses is stricter than on a CPU. |

## ARM64

| The same on every architecture | What ARM64 adds, and common code does not name |
| --- | --- |
| `FaultReport`, `FaultAnswer`, `ExitInfo`, all calls, rows, states, and the library | `Registers` with 280 bytes and its rules, `detail` from `ESR_EL1` |
| The mode of the process decides before a number does. | `svc` with any immediate enters at one vector and looks at the mode. |
| One frame for every entry | `SP_EL1` is the stack of the thread already. No entry of its own for each CPU, and no emergency stack for a trap |
| The kernel owns the bits of the flags that are not listed. | The debug bits, `SS` and `IL`, belong to the kernel. `BTYPE` is open. |
| A nudge and an answer end user mode. | `fault_stop` needs both here too. The broadcast that ADR 0062 allows for mappings takes no CPU out of user mode. Also the barriers of ADR 0062, and the read of `FAR_EL1` before interrupts are on |
| The write can change code that runs. | The program maintains its caches after it, as after a write of its own. |

## The exit record

`ExitInfo`, 56 bytes, is the exit record on every architecture. It can be read as long as somebody
has a handle to the process.

| Offset | Field | Size | Meaning |
| --- | --- | --- | --- |
| 0 | code | `u64` | Exit code, for reason 1 |
| 8, 16, 24 | address, instruction, detail | 3 `u64` | As in `FaultReport`, for reason 2 |
| 32 | reason | `u32` | 1 exited, 2 faulted, 3 ended through a process handle, 4 ended with its job, 5 its fault port has closed or its serving process has ended |
| 36, 40, 44 | class, cause, access | 3 `u32` | As in `FaultReport`, for reason 2 |
| 48 | flags | `u32` | 1 address is valid |
| 52 | reserved | `u32` | 0 |

Other fields are 0. ADR 0063 says when it can be read, and which cause gives which reason.

The old `wait`, which only x86-64 has, keeps its record with the vector until the break. A breakpoint
keeps 13 there, as today, although it now arrives with the vector 3. It has no value for reasons 3 to
5 and reports them as faulted with vector 255, which no x86 exception uses.

## `AuditUnavailable`

Error code 28, `AuditUnavailable`, means that the operation has to be audited and that there is no
room for its record. The operation had no effect.

- **Order.** It is the last check of all, after quota and memory, so a caller without the right
  learns nothing about audit. The kernel reserves the room in the hold in which the operation takes
  effect, never afterward.
- **Closed list.** ADR 0053 lists the operations that can return it. They grant or widen authority,
  or are privileged changes. Resuming a thread, `close`, `handle_replace`, and `fault_bind` with the
  port 0 are not among them. A service that audits its own operations reports the same condition in
  its protocol, before it changes anything.
- **Never refused, in any mode.** Revoking a domain, killing a job, ending a process, and closing or
  narrowing a handle only take authority away. They never return this error, also not in strict mode.
  Room for one record, of the first revocation or end, is part of the domain, job, or process from
  its creation, if the policy of the job that pays for it asks for records. Otherwise the end is only
  counted, in the closest job at or above the paying one whose own end is recorded, or in the root if
  that job was killed before, see ADR 0053. The record waits there until audit has confirmed that it
  is in a store that survives the end of the audit service, and the object stays until then. Only a
  crash of the machine or a loss of power can lose it.
- **Old calls**, as ADR 0048 defines them, return `Unavailable` instead, because 1.0 programs do not
  know code 28.

Until the audit work of ADR 0053 is built, no call returns this code, and no object keeps such a
record. From then on it is returned also while no audit service runs, when the queue is full.

## Limits until jobs exist

| Limit | Value | Reason |
| --- | --- | --- |
| Ports and foreign processes | Shared limits below | Port lists run through threads and processes. |
| Reports, valid tickets, requests | One for each of the 32 threads | Each thread reserves a separate heap record of at most 264 bytes on x86-64, including its ticket links. It goes back with the kernel stack slot. |
| Page tables in one address space | Grantable frames and job charge | The root and every private descendant count. Map and protect count exact missing tables and promise their frames and charge before marking a range, returning `OutOfMemory` with no effect if they do not fit. Large builds run in bounded groups. Unmap leaves tables charged until postorder teardown. |

Ports and foreign processes count against the 2,048 object slots in ADR 0067,
the 1,024 handles per table in ADR 0068, and the 128 processes and 16 threads
per process in ADR 0063. A port is as small as an empty channel end.

**A program with the permission can use up** all processes, threads, and objects, as ADR 0063 says
for every creator, and let 31 threads wait at a port that nobody answers. A foreign program itself can
create nothing. It can keep its service busy with calls, and only a CPU limit bounds that.

**The permission** is a mark on a process that only the kernel sets, for the programs it starts
itself from a fixed list. `spawn` and `process_create` never pass it on, and no call shows it. Without
a Linux service the list has only programs of test images. **So until jobs exist, the kernel has to
start a service that creates processes for `fork`.** One that a launcher starts, or starts again,
cannot. With jobs, bit 1 of the policy of the **calling** process's job replaces the mark.

## What stays open for the Linux service

The first Linux programs measure the round trip, and the record on Linux routing decides. Each part can
be added without a change to these calls.

| Question | Now | What an addition would be |
| --- | --- | --- |
| One call that answers and receives | Three calls: `fault_answer`, `object_wait` or a set, `fault_receive` | A new call. It has to say apart whether the answer took effect and whether a report came, because the codes 1 to 127 mean no effect. |
| A port for each foreign thread | One port for each process. A ticket belongs to the serving process, so the thread that receives a report can hand it to another through memory and `atomic_wake`. | `fault_bind` for a foreign thread, to another port with the same receiver's process. It is `Unsupported` today. |
| Vector registers of a stopped thread, for `fork`, signal frames, and debuggers | They stay with the thread and keep their values across a stop. | Two calls with the port, the ticket, and `VectorState` of ADR 0059. That record has its own size and format, so it grows without `Registers`. |
| Running the program in the thread of its service, as restricted mode does | The upper half of the range stays free. | Another transport. Tickets are not part of it. |

**One forwarded system call costs** four entries into the kernel (the trap, `fault_receive`,
`fault_answer`, `object_wait`), two thread switches, and two changes of the address space, if one CPU
does it all and each service thread sleeps between calls. A combined call would save two entries and no
switch. This is counted, not measured.

## Other systems

| System | What it does | Axiom |
| --- | --- | --- |
| Zircon, exceptions | A message on a channel carries a handle to the exception. It cannot be copied. Closing it passes the exception on, or resumes the thread if a property was set before. Channels exist for a thread, a process, and a job. A debugger can be asked twice. | The same way outward, once. A ticket is a number, so a system call creates and closes no handle, and a handler that dies loses nothing but its port. |
| Zircon, restricted mode | One thread runs both sides. `restricted_enter` switches it to the guest's registers and memory, and a system call or fault returns to its normal mode. Its state is in a memory object. A kick makes it leave, or keeps it from entering the next time. | Two threads and a report. The mark of a stop has the same rule for a thread that is not running. The free upper half keeps this open. |
| gVisor | Systrap catches system calls with a signal handler inside the program, which shares memory with the service. It also patches the instruction into a jump. The KVM platform runs the service as guest kernel. | The kernel itself is the catcher, so nothing of the service is in the program's memory. |
| seL4 | A fault looks like a call to the thread's fault endpoint. The reply capability works once, and is destroyed when the thread can no longer take a reply. One call replies and waits for the next. | The ticket has the same life. It is also void when the binding ends. The combined call is left open. |
| Linux, seccomp notification | A supervisor gets a cookie. It asks with a second call whether the cookie is still valid after it opened or read the memory of the target. | The copy takes the ticket and checks it in the hold that copies. No second question is needed. |
| Linux, `ptrace` | An interrupt can arrive as another stop that happens at the same time. `ESRCH` can mean dead, not stopped, or not traced. | Flag 4 says that a report satisfies a request. `NotFound` means that this ticket never works again. |

## Alternatives

| Alternative | Why not |
| --- | --- |
| Unix signals for native programs | They interrupt a thread at any point and run code on its stack. Every library would have to expect that. |
| A handle for each stopped thread, as in Zircon | Each Linux system call would create and close one. |
| A receiver that can move | While it is in a queue, nobody could answer the reports that were delivered. |
| A single step in the answer | Its first user is the debugger for Linux programs. The reserved field has room. |
| `swapgs` at each entry | Every handler that can interrupt an entry would have to find out which base is loaded. It gains only the stack of the `syscall` entry, which a stub for each CPU finds too. |
| A `fault_stop` that sleeps until the report is there | If an older report is delivered, the caller would sleep until somebody answers that one, and this can be its own task. |

## Consequences

- **A handler does not help a system call.** A call with a buffer on a stack page that does not exist
  yet returns `InvalidArgument` and raises no fault, so a program touches the page first.
- A native process can stop itself for good, for example with a handler that waits for a lock of the
  stopped thread, or a thread that serves several ports. A handler that must survive belongs outside.
- A program that sets TF gets a debug fault after each instruction, also in a foreign process. This
  gives a service a single step on x86-64, but it is no promise of this interface.

### Changes to earlier records

| Record | Change |
| --- | --- |
| [0044](0044-kernel-abi-version-and-entry-library.md) | This record says how a foreign trap is delivered. One order of `fault_stop` joins the exceptions to "no effect". |
| [0045](0045-memory-objects-and-user-copy.md) | The lowest and the last address of a foreign process. A void ticket is one more event that ends a wait for a page. |
| [0046](0046-handles-and-messages.md) | `HandleInfo` has a label for a thread handle too. A send that moves the receiver of a port returns `AccessDenied`. |
| [0047](0047-kernel-architecture-interface.md) | Numbers for the fault classes, and the replacement of `ExitStatus::Faulted(u8)`. Only a breakpoint of the kernel returns to its caller. |
| [0059](0059-threads-thread-local-storage-and-vector-state.md) | Step 4 of the switch loads the base of `gs` that belongs to the thread. The kernel keeps nothing there with several CPUs either. The state of a stopped thread is complete when no CPU claims it. |
| [0061](0061-atomic-waits-wait-sets-timers-and-clocks.md) | Settled of a serving process waits for its foreign processes. |
| [0062](0062-several-cpus.md) | The open decision about data relative to `gs` is settled, with no such data. A third emergency stack for each CPU, and registers that are equal or differ. `fault_stop` asks one CPU for a confirmation. The look at the mark comes after the work on the ports. |
| [0063](0063-delegated-process-control.md) | The open decision about foreign execution is settled. A holder of a ticket reads and writes another process by address, which is the one exception to its rule. The service makes threads in a running foreign process. A process settles after the foreign processes on its ports. `ADMIN` is control over the code. |

## Open decisions

| Decision | Owner | Deadline |
| --- | --- | --- |
| A call that answers and receives, a port for each foreign thread, the two calls for vector registers | Linux routing record, from measurements, and the first Linux program with `fork` or signals | Before the candidate |
| Bits of `pstate` that ARM64 programs own beyond the four | ARM64 user mode | Before the freeze |
| `syscall` for native programs | Kernel interface candidate, see ADR 0044 | In the candidate |
| SMAP and SMEP | The first work on real hardware | Before that support. E2 keeps the entries ready. |

## Order of work

Every case passes after each step, and each step is right without the later ones.

| Step | Content | Needs | Files | Can run beside |
| --- | --- | --- | --- | --- |
| 1, built | The library with the table of states, the order at a port, the way outward, and tickets, with [its results](#what-the-library-returns) and host tests, without a caller | | New `kernel/fault-port/`, `Cargo.toml`, `tools/check-layout.sh`, `docs/ARCHITECTURE.md` | Everything |
| 2, built | Rules E1, E2, E5, E7 to E10, and E12: one frame, one return to ring 3, the third emergency stack, the breakpoint gate with 13 in the old `wait`, and one function that sets the registers of E7 on a CPU. The case `exceptions` with its rows without a port. It reads class, address, and vector from the kernel's own record. | ADR 0062 step 2 | New `arch/x86_64/entry.rs`, `interrupts.rs`, `user.rs`, `gdt.rs`, `testing/`, `scheduler/mod.rs`, new `tests/exceptions.rs`, `user_negative.rs` | ADR 0061 step 8, and ADR 0063 steps 3 and 4b. The other steps of ADR 0062, and steps 2b to 6 of ADR 0060, share `arch/x86_64/` or the scheduler. ADR 0063 steps 1b and 4a share `user.rs`. |
| 3, built | Ports, 112 to 115, both conditions, bindings to threads and processes, the way outward, the port that a fault skips, the base of `gs`, cause and access of a fault, and the checks of `ExitInfo` | 1, 2; ADR 0063 step 4a | `protocols/kernel-abi/`, `runtime/native/`, `kernel/object-arena/`, `memory/heap.rs`, new `objects/fault_port.rs`, `objects/conditions.rs`, `objects/mod.rs`, `wait.rs`, `reaper.rs`, `process/mod.rs`, `scheduler/mod.rs`, new `syscall/fault.rs`, `syscall/mod.rs`, `object_wait.rs`, `syscall/wait_set.rs`, `messages.rs`, `handles.rs`, `arch/x86_64/vector.rs`, `user.rs`, `tests/exceptions.rs`, `tests/fault_negative.rs`, a program in `tests/kernel/`, `Cargo.toml`, `tools/build-image.sh` | ADR 0060 step 7, where one of the two merges first, because both change `Cargo.toml` and `tools/build-image.sh`. All others share the process, the waits, `arch/x86_64/`, or the interface crate. |
| 4, built | Address spaces with a range of their own and a count of page tables. A test kernel creates one from 0x10000 to one page below 2^46. | ADR 0063 step 3 | `objects/address_space.rs`, `memory/`, `arch/x86_64/paging.rs`, `syscall/user_memory.rs`, `memory.rs`, `kernel/mapping-table/`, `tests/mem_negative.rs` | ADR 0061 steps 7 and 8, ADR 0063 step 5. ADR 0060 step 3 and ADR 0062 steps 3a and 5b share `memory/`. |
| 5a, built | Foreign processes: the port in `process_create`, the permission, the mode before every number, `thread_create` and `thread_start`, the event start, faults and `int 0x80`, action 3, the end with the serving process and its count. `syscall` is still an invalid instruction. | 3, 4; ADR 0063 step 4b | `process/`, `objects/`, `syscall/process.rs`, `threads.rs`, `fault.rs`, `mod.rs`, `arch/x86_64/user.rs`, `entry.rs`, `protocols/kernel-abi/`, `runtime/native/`, new `tests/tickets.rs`, `tickets_negative.rs`, binaries in `tests/kernel/threadtest/`, `kernel/Cargo.toml`, `tools/build-image.sh`, `tools/test-serial.sh` | As step 3 |
| 5b, built | The `syscall` entry with a stub on each CPU, E3 in the function of step 2, and the refusal for native programs. `cpu_start` compares `IA32_STAR` and `IA32_FMASK` across CPUs while `IA32_LSTAR` differs per CPU. | 5a | `arch/x86_64/entry.rs`, `gdt.rs`, `user.rs`, `mod.rs`, `cpu_start.rs`, `cpu_start/testing.rs`, `testing.rs`, `testing/exceptions.rs`, `scheduler/mod.rs`, `tests/tickets.rs`, `tickets_negative.rs`, `exceptions.rs`, `tests/kernel/threadtest/src/bin/foreign_service.rs`, `tools/test-serial.sh` | 5c here, where the tests of one merge first, ADR 0061 steps 7 and 8, ADR 0063 step 5. Not ADR 0062 step 5a |
| 5c, built | 116 and 117 | 5a | `syscall/fault.rs`, `user_memory.rs`, `protocols/kernel-abi/`, `runtime/native/`, `tests/tickets.rs`, `tickets_negative.rs` | ADR 0060 step 7, ADR 0062 step 5a |
| 6, implemented | `fault_stop` (118), the request in the look of E12 and in the mapping-change wait, the confirmation of one CPU, and the case `tickets-stop` | 5a, 5b; ADR 0062 step 6 | `arch/x86_64/entry.rs`, `interrupts.rs`, `user.rs`, `objects/wait.rs`, `address_space.rs`, `syscall/fault.rs`, `scheduler/mod.rs`, `objects/fault_port.rs`, `kernel/cpu-state/`, `protocols/kernel-abi/`, `runtime/native/`, new `tests/tickets_stop.rs` | ADR 0063 step 5. ADR 0063 step 6 and ADR 0062 step 7 share `tools/test-serial.sh`, so one of them merges first. |
| 7 | The [list](#what-the-emulator-does-not-show) under KVM and on real machines, and what it finds | 6 | `docs/`, `tools/` | Everything that is not named in its files |

Paths without a leading folder are in `kernel/src/`. A step with a new case also changes
`kernel/Cargo.toml` and `tools/test-serial.sh`. Each step updates the invariants that it changes. The ports use the shared
condition table of `object_wait` and wait sets.

- In step 3, print the process and thread names only for a fault that remains unhandled
  after walking the ports. Measure kernel stacks when adding the stop record, particularly
  the thread allocation path. The record can stay in an allocation owned by the thread.
- In step 4, start the test thread at an address outside the original user window. Both
  the record check and kernel stack preparation already take the target's limits.
- In step 5a, validate the port in both holds of `process_create` and verify it is open
  before publication and before counting the foreign process against its server.
  Map reason 5 to the legacy ended status, as for reason 4 when jobs can end a process.
- Refuse an install into a foreign target with `Unsupported` after checking sources
  and before checking target state. A foreign process can use an empty table without
  allocating the native table. In the transfer rights check, refuse copies that ask
  for a fault-port receiver's `READ` and all moves of a receiver. Record a foreign
  process's first successful start so its process handle can travel.
- Settlement of a foreign process decrements its server's foreign-process count and
  lets the server resume settling. If teardown also made a last-handle link, freeing
  that foreign process decrements the server's drop count separately.

## Tests and evidence

No check waits for a time, compares durations, or relies on when a CPU is interrupted. Hooks in test
kernels stop a thread, a call, a CPU, or the reaper at a named place, and a lost wake hangs the case.
The counts of frames, objects, handles, kernel stacks, and heap memory are compared with the start of
each row. Each row of the failures and of the table of states gets a test beside these. Until pages can
be absent, a call waits in a test for the end of a change that a hook holds back.

| Case | Check | Mistake that must fail it |
| --- | --- | --- |
| `exceptions` | A stack grows by 16 pages through a handler thread of the same process. All 16 registers, both bases, and `rflags` are unchanged after each page. | A frame with a wrong register. A resume behind the instruction |
| `exceptions` | Each class of fault without a handler, with AC, DF, and TF set. The fault has its class, cause, access, address, and detail. The old `wait` shows the old vector, and 13 for a breakpoint. The case `user-negative` is unchanged. | A breakpoint gate for ring 0 only, or one that shows 3. A handler that goes on with AC set, which a hook reads |
| `exceptions-10` | Handlers at the thread and at the process pass on, close, or unbind while the report waits and after it was delivered. When pass on or unbind returns, the report is at the next port. In another run a hook holds the reaper after the close, and a new port is bound at the same level. The old fault goes outward, and a new one reaches the new port. | A way outward that starts again. A reaper that goes by the binding. A thread that has to run to move |
| `exceptions-10` | A handler faults after its only `fault_receive` returned `Busy`, and in a second run after one on another port returned `AccessDenied`. The next handler outward gets the fault. | A handler that waits for itself. A port skipped after a refused call |
| `exceptions-10` | A receiver cannot travel or be copied with `READ`. Failed reads and answers leave the queued report or ticket valid. A closed receiver defers the closed condition until the reaper finishes. Stops move outward in order, including at a replaced binding and when the receiver dies. Ending a process takes all its threads off a full port. | A second receiver, an early ticket, a stale answer, or a report or wait left behind. |
| `mem-negative` | Wide bounds, reservation and unmap across the whole range, isolated mappings at the ends, and the map and protect refusals at the table limit. Teardown returns all 515 tables. | Bounds from the caller, a table installed on refusal, or a teardown limited to the native window |
| `delegate-end` | A thread starts above the native window and uses the wide space for user copy, atomic words, and its thread pointer. Its root goes away at settlement. | Native bounds in the entry, buffer, atomic, or thread-pointer paths |
| `tickets` | A service starts a child, serves its start, 100 system calls, and page faults, and ends its threads one by one. The process ends with reason 1. The child has no handle, and its vector registers and bases keep their values. | A second route for `int 0x80` or for `syscall`. A stop that loses vector state |
| `tickets` | The service ends before and after each of its calls, also between the steps of `execve`. In further runs a hook holds the reaper while the child faults, while it makes a system call, and while it has only a thread that never started. In the last one the service closes its port just before it ends. Every child ends with reason 5 and has settled before the service. | A child that runs on, or that gets reason 2. A port whose work ends with the closer. A service that looks only at its open ports |
| `tickets-negative` | `syscall`, `int 0x80`, `sysenter`, `int3`, `int1`, other `int`, and a far call, each with TF, NT, AC, and DF set, after `mov ss`, and from the last mapped bytes. `rax` has the number of a native call with a visible effect. A foreign and a native process run each. | A number that is read before the mode. A mask without one of the flags. A last page that can be mapped |
| `tickets-negative` | A copy waits, and its ticket is answered, its thread ends, or the binding ends. It returns `NotFound`, and no byte is written. If the receiver is closed too, `InvalidHandle`. The same ticket at another port, twice, and after the renewal in `execve` | A copy that checks the ticket only once. A ticket looked up without its port |
| `tickets`, `tickets-negative` | A ring-3 service reads a child's write buffer and writes back a result. Bad permissions or an unmapped page cause no stores. Overlapping aliases use the staged source. A change in either space wakes the copy. | A partial write, aliased input read after a store, or a wait registered in only one space |
| `tickets-stop`, four CPUs | A child spins without a call. A hook holds back the answer of its CPU, and lets it go only when the caller has looked at the done number once and goes on waiting. Afterward the count of the child's returns to user mode does not change until the answer, and the report has all its registers. | A stop that returns after the mark. A nudge that loses a register |
| `tickets-stop`, four CPUs | A hook holds a CPU on its way to the child at the lock for the ports, until it has answered there. After `fault_stop` returns, the child does not run. | A look at the request before the work on the ports |
| `tickets-stop`, four CPUs | Hooks hold a system call before and after the hold of its report while the stop comes. The same with an older report that waits, and with one that is delivered. Flag 4 is on the first report after the request and on no other. | A flag on an older report. A request that is lost with an answer |
| `tickets-stop`, four CPUs | Two callers stop one thread, and a third thread receives and answers. With the rule of the service nothing runs before both agree. A second stop while the first report is delivered gets a report of its own. | One request for two reports |

The rows about audit, jobs, and dead guards come with that work: `AuditUnavailable` with no effect,
records that arrive later for a revocation and a kill, and a fault that goes through two jobs.

[Invariants](../invariants.md) that change: A5, I1, and I3 for the frame of every entry. I6 for the
breakpoint gate and the vector 18. I7 for the base of `gs`. I8 for the second entry and the gate of
`int 0x80`. U1 and P6 for a range of its own, G2 and G5 for its page tables. U4 for changed registers.
U6 for foreign traps. U8, because a fault can be repaired. U9 and S4 to S6 for stopped threads, the
request, and the last look. H4 and H7 for the receiver. O4, O7, and R4 for the end of a serving
process. X9 for two new conditions.

**Checked for this record.** The first form of the column "State", which said what the kernel did
before step 2, and the sums of the record sizes come from reading the
kernel and the tables here. The rules of Intel were read in the manual, and
other systems in their public pages, which were not tested.

The kernel exercises native fault ports in the first and tenth boots of `exceptions` on x86-64 QEMU,
and foreign processes with `int 0x80` in `tickets` and `tickets-negative`.

The `tickets-stop` case exercises stop requests through the x86-64 ABI.
See [status](../status.md) for the observed checks.

**Not checked.** Real hardware, KVM, and ARM64 parts of this decision still need their own evidence.
AMD's manual was not read again. Its statements about `sysenter` and null selectors come from earlier records. That it may save
an address that is not canonical is concluded from the Xen advisory. The numbers of entries and
switches are counted from the design.

## Sources

- Intel, *Software Developer's Manual*, version 093: [volume
  2](https://cdrdv2-public.intel.com/929352/325383-093-sdm-vol-2abcd.pdf), [volume
  3A](https://cdrdv2-public.intel.com/929359/253668-093-sdm-vol-3a.pdf). AMD, [volume
  2](https://docs.amd.com/v/u/en-US/24593_3.44_APM_Vol2).
- Zircon: [exceptions](https://fuchsia.dev/fuchsia-src/concepts/kernel/exceptions),
  [`restricted_enter`](https://fuchsia.dev/reference/syscalls/restricted_enter),
  [`restricted_bind_state`](https://fuchsia.dev/reference/syscalls/restricted_bind_state),
  [`restricted_kick`](https://fuchsia.dev/reference/syscalls/restricted_kick).
- gVisor: [platforms](https://gvisor.dev/docs/architecture_guide/platforms/),
  [systrap](https://gvisor.dev/blog/2023/04/28/systrap-release/).
- seL4, [reference manual](https://sel4.systems/Info/Docs/seL4-manual-latest.pdf), 2.2, 4.2.4, 6.2.
- Linux: [`ptrace(2)`](https://man7.org/linux/man-pages/man2/ptrace.2.html),
  [`seccomp_unotify(2)`](https://man7.org/linux/man-pages/man2/seccomp_unotify.2.html).

This record extends ADRs 0041 and 0044 to 0047. It revisits
[0011](../archive/adr/0011-processes-and-reclamation.md).
