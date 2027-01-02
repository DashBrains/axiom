# ADR 0063: Delegated process control

- Status: accepted
- Date: 2026-12-30

## Decision and scope

A program can build another program. It creates a stopped process, maps memory into it, installs
handles, creates its first thread, and starts it. It does all of this through handles, and the
kernel reads no file for it. A process can outlive every handle to it if its creator asks for that.
The end of a process becomes visible when its handles and its memory are gone.

| Part | State |
| --- | --- |
| The [states](#states) and [the end of a process](#the-end-of-a-process) for the processes that exist today, with the two changes for 1.0 programs | Decided here and built. No call and no record changes, so the version stays 1.11. |
| The start record | Decided here and built, since version 1.16. The kernel writes it for each program of a later version than 1.0 that it starts. The runtime reads it, and offers the grants and the first argument. The kernel and the process builder both write start records. |
| An ended address space, the reference of a change, and waits at the target | Built in 1.19. Test kernels could give a program a handle to another address space. `process_create` gives one to the creator in 1.20. |
| `process_create`, `process_end`, `process_exit_info`, targeted `thread_create`, names, the flag to outlive handles, and the limit of 32 unsettled processes | Built in ABI 1.20. The limit is gone. The 128 address spaces bound the processes now. |
| `process_install` and sending process and address-space handles through new channels | Built in ABI 1.21 |
| A process in another job, and charges | Later, with jobs and quotas ([ADR 0048](0048-jobs-and-quotas.md)). The request has the field. |
| Binding fault ports to native processes and threads | Built in ABI 1.22 with [ADR 0050](0050-exceptions-and-foreign-execution.md). |
| Foreign execution (`process_create` port, `int 0x80`, `syscall`, start reports, answer 3, and server settlement) | Built in ABI 1.24 with [ADR 0050](0050-exceptions-and-foreign-execution.md). ABI 1.25 adds ticketed memory copies. `fault_stop` remains planned. |
| Dead handles and guards | Later, with [ADR 0049](0049-revocation-domains.md). The rules are here. |
| The entry library in a new process | Later, with the kernel interface candidate ([ADR 0044](0044-kernel-abi-version-and-entry-library.md)) |
| All of this on ARM64 | Later, with ARM64 user mode |

Native programs have no `fork` and no `exec`. No call reads or writes the memory of another process by
address, except for a foreign thread that is stopped, with its ticket ([ADR
0050](0050-exceptions-and-foreign-execution.md#memory-of-the-stopped-process)). A creator uses a memory
object that both map.

A **creator** is the process that calls `process_create`, such as a loader or a supervisor. The
**target** is the process or the address space that a call changes.

## Objects and lifetime

**A process and its address space stay two objects.** A loader needs the address space only until
the start. A supervisor needs the process for as long as it runs. With one object, the right to
watch a process and the right to change its code would travel together. No call gets the address
space from a process handle.

**A process ends with its last process handle, unless it was created to outlive them.** This is the
rule of `spawn`, and it stays the default. Flag 1 of `process_create`, **outlives its handles**,
lets a running process go on without one. A created process ends with its last handle in both cases.
So a creator that dies leaves nothing half made.

The end of a loader must not end the programs that it started, so a loader needs the flag. Before
jobs exist, nothing can end a process with the flag and without a handle. It keeps its place, and
its claim to the console input, until it ends by itself or the machine restarts. **No service of the
system uses the flag before jobs exist.** With jobs, the end of the job ends such a process. A
process that holds a handle to itself, or two that hold each other's, have the effect of the flag.

### States

| State | Begins | Who holds the process | Who is woken at the beginning |
| --- | --- | --- | --- |
| Created | With `process_create` | Its process handles | |
| Running | With the first `thread_start` | Its process handles and its live threads | |
| Ended | In the hold that stores the reason. The same hold marks its address space as ended. | The same. The hold that takes off the last live thread gives the reaper a reference. If there is no live thread, the hold that ends the process does it. | Those who wait at its address space |
| Settled | In the last step of [the end](#the-end-of-a-process) | Its handles. The reaper keeps its reference as long as a process that this one dropped is not gone. | `wait`, `object_wait`, wait sets |
| Gone | With no handle left and every process that it dropped gone | Nobody. The object is freed. | `close` |

A created process that ends goes to the reaper as a running one does. Its peers and its teardown
need no second path.

| Call | Created | Running | Ended | Settled |
| --- | --- | --- | --- | --- |
| `process_install`, `thread_create` for another process | Works | `Busy` | `NotFound` | `NotFound` |
| `thread_start` from another process, for a thread that has not started | Starts the process | `Busy` | `NotFound` | `NotFound` |
| `thread_create` and `thread_start` for a foreign process ([ADR 0050](0050-exceptions-and-foreign-execution.md#threads)) | Works | Works | `NotFound` | `NotFound` |
| Any call on the address space | Works | Works | `NotFound` | `NotFound` |
| `process_end` | 0, it ends | 0, it ends | 0, nothing changes | 0, nothing changes |
| `process_exit_info` | `Busy` | `Busy` | `Busy` | The record |
| `object_wait` for settled | Waits | Waits | Waits | Ready |
| `wait` | Waits | Waits | Waits | The result |
| `handle_info` | Works | Works | Works | Works |

A thread that is still live in an ended process gives `AlreadyExists`, as [below](#failures), except
a foreign thread marked to end (for example by action 3 or by ending its process), which returns
`NotFound` from the hold that marks it.

A handle to a settled process still names its exit record, label, and name. The kernel also
remembers whether the first thread started, for transfer checks.

**`close` keeps its promise of version 1.0.** If the last handle to a process closes and the process
ends by that or has ended before, `close` returns when it is gone. So it also waits for each process
that this one dropped, by a `close` or in its teardown. The links are those of
[ADR 0059](0059-threads-thread-local-storage-and-vector-state.md#closing-the-last-handle). **A queue
that a teardown discards makes them too:** each process whose last handle was in it is linked to the
process that is torn down. A queue that a `close`, a failed send, or anything else discards outside
a teardown makes no link. A process that still has handles has no link of its own, so the walk ends
there and the links still form a tree. The walk that prevents a circle can include settled
processes, so its limit is the arena's 2,048 object slots.
`wait` and `object_wait` return at settlement without waiting for dropped
processes. Under [ADR 0050](0050-exceptions-and-foreign-execution.md#when-a-port-closes),
they wait for foreign processes created on the serving process's ports.

### How handles travel

| Handle | In a message, or into a new process | Reason |
| --- | --- | --- |
| Process whose first thread started | Yes, with `TRANSFER`, including after settlement | The end of a process empties its table, whoever has a handle to it. So two processes that hold each other leave nothing behind when they end. |
| Process that never started | `Unsupported`, even after it ends | A channel end installed in it could hold its own handle in the queue, and nobody could start or end it. |
| Address space from `process_create` | Yes, with `TRANSFER` | It refers to memory objects, which refer to nothing. |
| Address space from `address_space_self`, thread | No | As today, they have no `TRANSFER`. |

Only the new channels and `process_install` carry a process or an address space. The old `send` and
a grant of `spawn` return `Unsupported` for both when the source has the required rights. An
`address_space_self` handle lacks `TRANSFER`, so the earlier rights check refuses it.

A dropped message can hold the last handle to a process, which then ends. Its last reference goes to
the reaper and not onto the release list. An address space on that list adds nothing, because its
process holds it until it is empty. So the bound of 63 references stays (X2).

## Rights

| Object | Right | Allows |
| --- | --- | --- |
| Process | `READ` | `object_wait`, wait sets, `wait`, `process_exit_info` |
| Process | `WRITE` | Adding to a created process: `process_install`, `thread_create`. With ADR 0050 also a thread to a foreign process that runs. |
| Process | `ADMIN` | `process_end`, `fault_bind`, and starting it through a thread. |
| Thread | `ADMIN` | `thread_start` and `fault_bind` |
| Address space | `READ` | `address_space_info`, `address_space_query` |
| Address space | `WRITE` | `address_space_map`, `address_space_reserve`, `address_space_protect`, `address_space_unmap` |

`process_create` returns the process with `READ`, `WRITE`, `ADMIN`, `DUPLICATE`, and `TRANSFER`, and
the address space with the same rights but `ADMIN`. The handle from `spawn` keeps `READ` alone.

- **A thread handle has at most the rights of the process handle it was made with.** `thread_create`
  with a target returns `READ`, `WRITE`, `ADMIN`, and `DUPLICATE` as far as the process handle has
  them. So whoever has `WRITE` alone can fill a process and cannot start it.
- **What lasts beyond a call keeps the guards of every handle that the call used** (ADR 0049). An
  installed handle has those of its source and of the process handle. A thread handle has those of
  the process handle. A mapping has those of the object and of the address space. A new process and
  its address space have none, so a loader that is restarted takes nothing back.
- **No path gives a process more than its creator had.** An installed handle has at most the rights
  of its source. The maximum of a mapping stays within the rights of the object handle in the
  caller's table. `EXECUTE` comes with that handle. The policy of ADR 0048 was asked when the object
  was made, and a map does not ask again.
- **No mapping is writable and executable at once.** A loader writes code through a mapping of its
  own, removes that, and maps the object in the target for read and execute.
- **`WRITE` on the address space of a running process is full control over it.** The holder can
  replace the code, which acts with every handle of the process. So a loader closes this handle
  after the start, unless its own record says why not. The kernel does not close it, because the
  serving process of a foreign program needs it.

**`ADMIN` on a process grants control over its code through fault ports.** The holder can bind a port and
answer each fault with any registers ([ADR 0050](0050-exceptions-and-foreign-execution.md#binding)). A
handle that is passed on so that somebody can end the program passes this on too.

No call ends one native thread from outside. Another thread could wait for a lock that this one holds. A
foreign thread ends with the answer 3 of ADR 0050.

## The calls

New calls have numbers from 108, after those of ADR 0061. All are provisional. None has a deadline.

| Call | Arguments | Right | Result |
| --- | --- | --- | --- |
| `process_create` (108) | pointer to `ProcessRequest`, pointer to `ProcessCreated` | None | 0 |
| `process_install` (109) | process, `HandleTransfer` array, count `u32` from 1 to 8, pointer to as many `Handle` | `WRITE` | 0. It writes eight bytes per handle, with the target's value in the low 32 bits, in input order. |
| `process_end` (110) | process | `ADMIN` | 0. A process that ends itself does not return. |
| `process_exit_info` (111) | process, pointer to `ExitInfo` | `READ` | 0 |
| `thread_create`, changed | process or 0, flags 0, pointer to a name of 32 bytes or 0 | `WRITE`, none for 0 | Handle in the caller's table |

`process_create` joins the closed list of calls without a handle in ADR 0044. A handle to the
caller's own process in `thread_create` does what 0 does, with the rights and guards of that handle.

`ProcessRequest`, 64 bytes:

| Offset | Field | Size | Accepted values |
| --- | --- | --- | --- |
| 0 | job | `Handle` | A job with `WRITE`, or 0 for the caller's own. Until jobs exist, no handle has this kind. |
| 8 | fault port | `Handle` | 0 for a native process. A fault port with `WRITE` creates a foreign process when the caller has permission and the port is open. Without `WRITE` or permission it returns `AccessDenied`, a closed port returns `PeerClosed`, and a different object kind returns `WrongKind`. |
| 16, 18 | major and minor version | 2 `u16` | The version in the note of the program. 0 and 0 with a fault port. |
| 20 | flags | `u32` | 1 outlives its handles |
| 24 | name | 32 bytes | See [Names](#names) |
| 56 | reserved | `u64` | 0 |

`ProcessCreated`, 32 bytes, has in order: process `Handle`, address space `Handle`, the address of
the entry library or 0 as a `u64`, and a reserved `u64`.

**The creator states the version, and the kernel checks it** by the table of ADR 0044. The version
decides which calls the new process reaches and whether the kernel maps the entry library. A wrong
statement harms only the new process. A program of version 1.0 starts through `spawn` alone, because
its entry registers carry four grants.

`ExitInfo` has the layout and the reasons of ADR 0050. A fault in a changing range
reports cause 2 if the change's final permissions forbid the access, including during an unmap.
The program ignores reserved output fields in both `ProcessCreated` and `ExitInfo`.

**Other calls with a target.** The six calls on an address space take any one that the handle names,
with the limits of that one. `thread_start` checks the entry, stack, and thread pointer against
the limits of the target's address space. A thread of a foreign process starts without both (ADR 0050). The thread object
keeps these limits, so the check does not change when the process is gone. `wait` also takes a process
from `process_create`. `address_space_self`, `thread_self`, `thread_exit`, `thread_set_pointer`, and
`exit` act on the caller only. Device registers map only into the driver's own address space ([ADR
0060](0060-device-access-from-user-space.md)).

### Failures

The rows follow the [stages of a call](0045-memory-objects-and-user-copy.md#the-stages-of-a-call).
The first row that applies wins, and none has an effect. A row about several handles is checked for
all of them before the next row.

| | Case | Result |
| --- | --- | --- |
| 1 | A handle argument is stale, dead, of another kind, or lacks the right. | `InvalidHandle`, `Revoked`, `WrongKind`, `AccessDenied` |
| 2 | A count of 0 or above 8, or a flag of `thread_create` | `InvalidArgument` |
| 3 | A record or an array is outside the range, not mapped, or not readable. | `InvalidArgument` |
| 4 | A page of it cannot be supplied. | `PageUnavailable` |
| 5 | A value in it is not accepted. For `process_install`, an unknown operation or right, or one handle value listed twice | `InvalidArgument` |
| 6 | `process_create` without a fault port: the kernel does not serve this version, or it is 1.0. | `AbiMismatch` |
| 7 | An output is outside the range, not mapped, or not writable. | `InvalidArgument` |
| 8 | A handle in a record is stale or dead. | `InvalidHandle`, `Revoked` |
| 9 | The job or the fault port has another kind or lacks the right. A handle to install lacks `TRANSFER`, `DUPLICATE` for a copy, or a right that is asked for. A reader is to be copied, or the receiver of a fault port is to be moved. The caller lacks permission to create a foreign process. | `WrongKind`, `AccessDenied` |
| 10 | A handle to install is a process that never started, has another kind that cannot travel, is an endpoint of the old `channel`, or names an operation for lent memory. The target of `process_install` is a foreign process, whose own table stays empty. Later: an installed handle would need a fifth guard. | `Unsupported` |
| 11 | The state of the target, from [the table](#states). For an address space this comes before the rows of ADR 0045 about its mappings, and after those about numbers. For `process_create`, a closed fault port returns `PeerClosed`. | `Busy`, `NotFound`, `PeerClosed` |
| 12 | No room in a job, later | `QuotaExceeded` |
| 13 | No room: a process, a thread, an object, a handle slot in the caller or the target, a frame, or a label | `OutOfMemory` |
| 14 | A page of an output cannot be supplied. | `PageUnavailable` |

- `process_install` uses the check of `channel_send`, so a rule about what travels has one place in
  the code. Lent memory is refused, because its guard belongs to the reader of a channel.
- `thread_start` keeps the rows of ADR 0059. `Busy` for a running native process comes after
  `NotFound` for a stopped thread (or a foreign thread marked to end, from the hold that marks it)
  and `AlreadyExists` for any other live thread.
- The job and the fault port are checked as handles from the start. So their work later changes no
  result of a request that names neither.

### Bounded steps

| Call | Work |
| --- | --- |
| `process_create` | One hold checks rows 1 to 11. Then the call makes the empty page tables and the tables on the heap without the lock. A second hold checks again, takes a place, two objects, and two handle slots, and writes the result. A failure gives everything back outside the hold. |
| `process_install` | After copying the input, one hold checks up to 8 handles and all free slots, installs the whole batch, and writes the values. It wakes the threads that wait on a moved handle and removes that handle from their wait sets. |
| `thread_create`, `thread_start` | One hold each. The hold of the first `thread_start` makes the process running, so an install comes before it or gets `Busy`. |
| `process_end` | One hold stores the reason and marks live threads in batches of 16. It does not wait. |
| Map, protect, unmap | Groups of 512 pages, as today |

### A change in another address space

**One function gives out an address space for a change or a query, and an ended one is `NotFound`.**
Every hold of a change goes through it. The handle lookup can still read the limits to check numeric
arguments before it checks the state. The reaper detaches the root and mappings before it frees them.
The object stays empty with its limits until its last reference goes.

**A change holds one reference to the address space object** from its first hold to its end. So the
shell is still there for the next hold, also if every handle to it has closed meanwhile, and the
result is `NotFound` and not `InvalidHandle`. The object counts until the call has returned. The
last reference to a shell frees neither page tables nor frames.

| During the change | Result |
| --- | --- |
| The range is already changing | The thread waits at the target's address space, as a thread of the target would. |
| The target ends | The next hold gives up the change, and the call returns `NotFound`. This also holds for a thread that changes its own address space. The table of the target owns the reserves and the references, and the teardown releases them. |
| An unmap has taken an object out of the table | The changer releases this one reference itself. So the frames of one object can come back after the target has settled. |
| Only the caller ends | Its thread finishes the change before it stops, as today. |
| Threads of the target run on other CPUs | The request to forget old translations goes to the CPUs that have the root of the target ([ADR 0062](0062-several-cpus.md#taking-access-away)). If the target ends meanwhile, the changer still waits for its answers and then finds the shell. |

The teardown waits for no change. It starts after no CPU has the root of the target. On the
present single CPU, each group invalidates translations for its target root if it is loaded.
This also holds for a test space with wider limits. Each group's addresses and root come from
that space. The request and its acknowledgments belong to the work that starts several CPUs.

## What a program finds at its start

**Every program built for the version with this record starts the same way**, whether `spawn`, a
loader, or the kernel at boot started it. A program of version 1.0 keeps its registers.

| | x86-64 | ARM64 |
| --- | --- | --- |
| Address of the entry library's ELF header, or 0 | `rdi` | `x0` |
| Address of the start record | `rsi` | `x1` |
| All other general registers | 0 | 0 |
| Stack pointer, a multiple of 16 | `rsp` | `sp` |
| Thread pointer | `fs` base is 0 | `TPIDR_EL0` is 0 |
| Vector registers and flags | Initial state of ADR 0059 | The same rule, set by the ARM64 work |

- **The stack** has at least 64 KiB, and nothing is mapped in the page below it.
- **Thread-local variables** are the program's own work. Its runtime makes the block and calls
  `thread_set_pointer`, as today.
- **The entry library** is mapped by `process_create`, so no loader can supply another file. The
  loader passes on the address that the call returned.

### The start record

The record replaces `StartData`. It is one block of bytes at a multiple of 8. All numbers are
little-endian, and all offsets count from its start.

| Header, 16 bytes | Field | Size |
| --- | --- | --- |
| 0 | format, 1 | `u32` |
| 4 | length of the block up to the end of the last item, at most 64 KiB | `u32` |
| 8 | number of items, at most 32 | `u32` |
| 12 | reserved, 0 | `u32` |

The items follow the header, 16 bytes each, with kind, count, offset, and length as four `u32`.

| Kind | Content |
| --- | --- |
| 1 handles | `count` entries of 16 bytes: `Handle`, role `u32`, argument `u32` |
| 2 arguments | `count` strings, one behind the other. Each is its length as a `u32`, its bytes, and a zero byte that the length does not count. |

| Role | Handle | Argument |
| --- | --- | --- |
| 1 control | Reader of the control channel ([ADR 0052](0052-service-lifecycle.md)) | 0 |
| 2 directory | Connect endpoint of the directory, `WRITE` alone | 0 |
| 3 domain | Revocation domain, `WRITE` alone | 0 |
| 16 grant | A grant of `spawn` | Its place, from 0 to 3 |
| From 0x1000 | Agreed between one creator and one program | Theirs |

| Rule | A record that breaks it |
| --- | --- |
| An offset is a multiple of 8. Items are listed by rising offset, behind the list of items and inside the block, and do not overlap. | Is refused |
| Each kind occurs once at most, with a count of at least 1. No argument means no item. One empty argument is an item with one string of length 0. | Is refused |
| Count and length match exactly. A string can hold zero bytes, because `spawn` passes any bytes. | Is refused |
| The roles 1 to 3, and each place of role 16, occur once at most. | Is refused |
| A program ignores kinds and roles that it does not know. A role that it needs and does not find is its own error. | |

- **Growth.** A new kind or role is an addition, such as an environment, the name of the program, or
  program headers. The meaning of a number never changes. Any other change needs a new format number
  and a new major version.
- **Place.** `spawn` puts the record at the top of the stack. A loader can map it as an object of
  its own. The program can read it as long as it runs. It does not write to it or unmap it, because
  it can share pages with the stack.
- **`spawn`** writes the grants with role 16, because the kernel cannot know what a grant is for.
  Its argument bytes are one argument. The runtime keeps offering grants by place. No argument
  bytes are no argument, so a program cannot tell them from one empty argument of another creator.
- **Memory.** The kernel builds the record on its own stack and copies it into the new stack, before
  the program can run. A start that fails after that gives the record back
  with the stack.
- **No secret goes into the arguments.** The creator can read them.

### Who checks what

| Check | By |
| --- | --- |
| The ELF file, before anything is mapped | The creator, with `elf-check`. The kernel checks only the range and the rights of each map. |
| Entry address and stack | The kernel, as in `thread_start`. An entry without code is a fault in the new process. |
| The start record | The runtime of the new program. A record that is refused ends the program with status 101. |
| What a handle is | The new program asks `handle_info` before it relies on a kind or a right. |

The new program cannot defend itself against its creator, which chose its code. These checks find
mistakes. The runtime cannot ask whether anything is mapped at the address in `rsi`, so a wrong one can
also be a fault. The kernel writes the record for `spawn` and never reads one.

## Names

A process and a thread have a **name** beside their numeric label (ADR 0046).

- It has 32 bytes, with zeros at the end. It uses the ASCII letters `A` to `Z` and `a` to `z`, the
  digits, `.`, `_`, and `-`. Any other byte, or one that is not zero after a zero, is
  `InvalidArgument`. So a name cannot imitate another part of a log line. It can be empty.
- The creator sets it once. The kernel names the programs that it starts itself after their file when the file name fits these rules. Otherwise the name is empty. A
  child of the user `spawn` call has an empty name, because the call gets an open file and no name.
- The kernel prints label and name in its messages about faults. No call returns a name yet.
- **A name is a claim by the creator.** Two processes can have the same one. No rule, policy, or
  audit record identifies a program by it.

## The end of a process

| Cause | Reason in `ExitInfo` | Code |
| --- | --- | --- |
| `exit` | 1 | The code of the call |
| The last live thread leaves with `thread_exit` | 1 | 0. `thread_wait` returns the code of the thread. |
| A fault that nobody handles | 2 | 0, with the fault |
| `process_end`, or the last handle | 3 | 0 |
| Its job is killed | 4 | 0 |
| Its fault port has closed, or its serving process has ended | 5 | 0 |

The first cause that takes effect stays. Threads that never started do not keep a process alive.

1. One hold stores the reason, marks the live threads, stops the created ones, and marks the address
   space as ended. From here on the process takes no handle, no mapping, and no thread.
2. Each thread unwinds and stops. **No handle closes and no channel end loses a right before the
   last thread has stopped and no CPU claims one** (ADR 0062).
3. The reaper stops the devices that the process drives, one in each step ([ADR
   0060](0060-device-access-from-user-space.md)). Their bus mastering is off from then on.
4. One hold withdraws the rights of its channel ends. Then the reaper tells those who watch them,
   one end in each step. The queue of an end goes in its step, if the process had the reader. No
   other handle to the end can take the queue before that, so every process in it gets its link.
   The detached record carries that teardown dependency while the reaper releases its references
   [ADR 0070](0070-detached-channel-queues.md).
5. The reaper closes the other handles, one reference in each step. The claim to the console input
   goes with the console handle.
6. The reaper takes the mappings and the root out of the address space in one hold and drops the
   process reference. Outside that hold it frees the page tables in groups, then releases each mapped
   object. A handle or an unfinished change can keep the shell alive.
7. **One hold makes the process settled.**

The hold that ends the process takes its threads off their fault ports. From
that hold, ports whose receiver belongs to the process refuse tickets and new
bindings. The reaper marks those ports before step 3 and moves their stopped threads
outward in later holds. When teardown drops the last handle of a live foreign
process whose fault port has already closed, reason 5 wins over reason 3, while
any earlier recorded reason stays. With foreign execution, step 7 also waits for each
process created on those ports. [ADR 0050](0050-exceptions-and-foreign-execution.md#when-a-port-closes)

This runs for every process that has ended, also if handles to it exist. The reaper takes **one step
for each ended process in turn**, and the signals of step 4 are such steps. So a process with many
files to close does not hold back one that has none. One step can still last as long as the last
close of a changed file.

- **Nothing of the process writes after a peer has seen `closed`.** Step 4 follows the last return
  of every thread to the kernel. The exception is a device that the process had started. It begins
  no write after step 3, but one that it has begun can still land. Its frames stay taken until its
  reset has ended, and settled does not wait for that (ADR 0060).
- **One hold** releases at most one reference. The atomic withdrawal of step 4 can visit
  up to 1,024 records for distinct objects in the table. Each later scan
  visits up to 256 slots.
  These bounds also apply to a process that never had a live thread.
  Freeing one address space is one step outside the hold (O7 and ADR 0068).
- **A message that carries the handle stays.** Its receiver can read the exit.

## Limits until jobs exist

| Limit | Value | Reason |
| --- | --- | --- |
| Processes that are not settled | 32 | Today the 32 threads imply it. A created process has no thread. The bound of 128 watchers for one object in ADR 0061 relies on it. |
| Live registered roots | 128 | Starts at 32 slots and grows by doubling up to a temporary cap of 128 until jobs replace it (P7, ADR 0067). |
| Threads | 32 system-wide, and up to 256 in a process | Chunked in 16-member blocks up to 256 per process until jobs add quotas; 32 live stacks system-wide until IPC counters widen. |
| Handles per table | 1,024 | ADR 0068 |
| Shared object slots | 2,048 | ADR 0067 |
| Ranges per address space | 1,024 | Temporary cap until jobs replace it; bounds linear scans and shifts in one kernel lock hold (G3, ADR 0067). |
| Page tables in one address space | Grantable frames and job charge | The root and private descendants count against the target, whoever maps. Exact preflight promises frames and charge before marking; large builds and postorder teardown run in bounded groups ([ADR 0050](0050-exceptions-and-foreign-execution.md#limits-until-jobs-exist)). |

**One creator can use up everything**, and more easily than with `spawn`:

- `process_create` needs no handle, and `spawn` needs an open program file. So every program can
  take all 32 places. Then `spawn` fails with `OutOfMemory` for all others.
- With pages far apart in targets, private page tables can consume all grantable frames above the
  260-frame emergency reserve until job quotas enforce per-job limits.
- Settled processes stay as long as a handle to them, also one in a queue. Together they can fill
  the arena's 2,048 slots.
- With the flag, this can last until the machine restarts.

Jobs replace these numbers with charges. The process, its address space, page tables, handle table,
and threads are charged to the job in the request. A handle slot is charged to the job of the table
that has it. Row 12 of the failures has the place for it.

## The old path

- `spawn` keeps its arguments, results, and order of errors. It reads the file, checks it with
  `elf-check`, and then uses the same internal operations as the new calls. All of it takes effect
  or nothing.
- `wait` keeps its record. Reasons 3 to 5 show there as a fault with the number 255, as ADR 0050
  says.
- The kernel starts the first program with this loader for good. `spawn` and `wait` go at the break.

**Version 1.0 programs see two changes**, both because a process gives everything back when it ends:

| A 1.0 program keeps the handle to an ended child | Until now | From now on |
| --- | --- | --- |
| The child had a child of its own, which still runs. | It runs until the first handle closes. | It ends with its parent. |
| The child had an end of an old `channel`. | The peer sees `PeerClosed` when the handle closes. | It sees it when the child has ended. |

A parent that kept the handle held files, memory, and channels of an ended program without knowing
it. The new rule is needed so that an instance can start after the old one has let go. `wait`
returns later than today, with the same result.

## Interface version

Each step with a change for programs raises the minor version of the kernel interface. Every
program is built again then, so the start record reaches all current programs in one step. Until the
freeze, all numbers, records, roles, and limits here are provisional. The break renumbers the calls.

## Other systems

| System | What it does | Axiom |
| --- | --- | --- |
| Zircon | `zx_process_create` takes a job and a name and returns a process and the root of its address space. `zx_process_start` moves one handle into the process, its bootstrap channel. A message there brings the other handles, each with a number for its purpose, and the arguments. The loader passes the address of the vDSO in the second register. | The same split and the same idea of roles. Handles are installed before the start, and the record lies in memory. So a program needs no call to read it, and no message can be late. |
| Zircon | The page of `zx_process_create` says that a process is destroyed when its last handle closes. The page of the process object does not list this among the ways to end. | The creator chooses, and the record states the default. |
| Zircon | The loader maps the vDSO from a handle, and the kernel limits that mapping. | The kernel maps the library itself, as ADR 0044 decided. |
| Zircon | `zx_task_kill` ends a process or a job, not a thread, and does not wait. | The same |
| Fuchsia | `fuchsia.process.Launcher` builds a process for its clients. It can also return the unstarted parts. A job policy forbids direct construction in most of the system. | A loader service comes later. It starts the program itself, because a created process does not travel. |
| seL4 | There is no process object. A thread gets its address space and its capabilities, then its registers, and is resumed. The first thread gets a page with typed blocks that a reader can skip. | A process is an object, because a table, an end, and later a charge need one owner. |
| Genode | The parent fills the address space of the child from its own budget and starts a thread at the ELF entry. The child begins with one capability, to its parent. | Several handles with roles. The directory of a component need not be its parent. |

## Alternatives

| Alternative | Why not |
| --- | --- |
| One object for process and address space | Whoever may wait for a program could also change its code. |
| Every running process outlives its handles | Before jobs exist, a crash of any creator would leave processes that nobody can end. |
| No process outlives its handles | The end of the loader would end every program that it started. |
| A process without a handle gets a parent, as in Unix | It needs a tree of processes beside the tree of jobs. |
| Settled before the teardown, as ADR 0061 has it | A supervisor would start the next instance while the files and the memory of the old one are still in use. |
| Settled only when dropped children are gone | One child in a long disk request would hide the end of its parent. |
| A handle to a created process travels | It needs a check for cycles through installed channel ends. No design needs it. |
| `process_start` as a call of its own | `thread_start` takes the entry, the stack, and two arguments already. |
| Installing handles or starting further threads from outside after the start | A program could be changed while it runs. A message gives it a handle in the open. |
| Handles in the request of `process_create` | The creator would need all handles before the first map, and one bad handle would cost the whole process. |
| A bootstrap channel | See the first row on Zircon. |
| The kernel reads the version note itself | It would need the file or its address in the target. A creator that lies gains nothing. |
| A call that writes into another process | A second way beside mappings, with its own checks of permissions. ADR 0050 has one for a stopped foreign thread, because its ticket has to be checked in the hold that copies. |
| Finishing a change in an ended address space, or taking it back page by page | The teardown frees the same pages at once. |

## Consequences

- An ended child no longer keeps memory, files, or channels while its parent has the handle.
- The runtime parses one more record at its start.
- A supervisor without jobs keeps the handles of what it started, or loses the programs.
- The kernel's loader and `spawn` stay beside the new calls until the break. Tests cover both.

### Changes to earlier records

| Record | Change |
| --- | --- |
| [0035](0035-boot-artifacts-and-program-validation.md) | For `spawn` the kernel validates the whole program before it maps anything, as today. For the new calls the creator does it. |
| [0044](0044-kernel-abi-version-and-entry-library.md) | The start record replaces `StartData` and the entry registers, for every program built for the version with this record or later. `process_create` joins the closed list, and `thread_create` stays on it only without a target. Code 21 `AbiMismatch` does not retire. The break does not remove the rule that the last process handle ends a process, because it is the default of `process_create`. The two changes for 1.0 programs. "No effect" gets one more exception: a change that the end of its target has stopped returns `NotFound`, and a thread of the target can have used a page of it before. |
| [0045](0045-memory-objects-and-user-copy.md) | The calls take the address space of another process. `NotFound` for an ended one gets a row. A change in an ended address space is given up, and no thread finishes it. Mapping into another process is no longer outside the scope. |
| [0046](0046-handles-and-messages.md) | `process_install` is one more path into another process. Processes that have started and address spaces travel in new messages, and `channel_send` tells a created process apart. A parent can move a reader into a new process. |
| [0048](0048-jobs-and-quotas.md) | The job in the request can be 0 for the caller's own. A change in the address space of a killed job is given up and not taken back by steps 2 and 3. The table of fixed limits gets the 32 processes. The end of a job ends processes that outlive their handles. |
| [0049](0049-revocation-domains.md) | Guards of an installed handle and of a thread handle. In an ended address space nobody undoes an unfinished change or withdraws a mapping with a dead guard. The teardown does both, and quiesced waits for it. The open decision is settled. |
| [0050](0050-exceptions-and-foreign-execution.md) | Creation, the right `ADMIN` that ends a process, and the last thread are settled. `process_exit_info` comes with this work. Reason 3 covers `process_end` and the last handle. |
| [0051](0051-system-manifest-and-settings.md), 0052 | The first three handles come in the start record with the roles 1 to 3. |
| [0053](0053-event-log-and-audit.md) | Operation 18 is `process_end` by another process. An end with the last handle is not recorded, like what ends with its parent. |
| [0059](0059-threads-thread-local-storage-and-vector-state.md) | The last handle does not end a process with the flag. The teardown starts with the last stopped thread and not with the last handle, and the reaper has a reference meanwhile. An ended process with a handle no longer keeps its table and memory. A change in an ended address space is given up. A queue that a teardown discards makes links. The claim to the console ends with the process, also if nobody has called `wait`. `thread_create` takes a target and a name, and its handle can have fewer rights. `thread_start` checks the limits of the target and can return `Busy`. The open decision is settled. |
| [0060](0060-device-access-from-user-space.md) | Another address space can now be named, and a map of registers there stays refused. The end of a driver can be visible before its device is reset. |
| [0061](0061-atomic-waits-wait-sets-timers-and-clocks.md) | A process is settled after its teardown, so the ends of old channels are closed before. The signals to those who watch are steps in the turn of one process, and no longer all come before the reaper takes another thread. `process_install` removes a moved handle from the wait sets. The 32 processes are a limit of their own. Its order of work changes, see [below](#order-of-work). |
| [0062](0062-several-cpus.md) | The thread that runs a change does not finish it if the target has ended. The root in a request is that of the target. The first long hold at the end also occurs for a process without live threads. |

## Open decisions

| Decision | Owner | Deadline |
| --- | --- | --- |
| A call that returns the name, or a list of processes | The first tool that shows them | Can come after the freeze |
| Random addresses for code and stack, and programs that can be moved | The process loader | Before the freeze. No call changes. |

## Order of work

Every case passes after each step, and each step is right without the later ones.

| Step | Content | Needs | Files |
| --- | --- | --- | --- |
| 1a | A writer and a parser of the start record with host tests, without a caller and without a new version | | New `protocols/kernel-abi/src/start.rs`, one line in its `lib.rs` |
| 1b | `spawn` and the kernel's own starts write the record, and the runtime reads it. | 1a; ADR 0061 step 3 | `protocols/kernel-abi/`, `runtime/native/`, new `process/start.rs`, `mod.rs`, `usermode.rs`, `memory/mod.rs`, `tests/spawn.rs`, new `spawn_start.rs`, `abi_version.rs`, `hooks.rs`, `tests/kernel/threadtest/`, `tests/kernel/archived/`, `tools/build-image.sh` |
| 2 | The end: the states, the teardown with handles left, one step for each process in turn, settled last, the claim to the console, and the links from a queue that a teardown discards | The first half of ADR 0061 step 4 | `objects/reaper.rs`, `objects/mod.rs`, `wait.rs`, `ipc/mod.rs`, `process/mod.rs`, `syscall/process.rs`, `tests/last_close.rs`, `stop.rs`, `process.rs`, `threads.rs`, `spawn.rs`, new `delegate_end.rs`, `tests/kernel/archived/`, `tools/build-image.sh` |
| 3 | Built. The ended address space, the state check, the shell, the reference of a change, changes that are given up, and waits at the target. A test kernel hands out a handle. | 2 | `objects/address_space.rs`, `objects/mod.rs`, `device.rs`, `page_fault.rs`, `reaper.rs`, `process/mod.rs`, `syscall/memory.rs`, `user_memory.rs`, `atomic.rs`, `tests/hooks.rs`, `processes.rs`, `stop.rs`, `stop_calls.rs`, `fault_wait.rs`, `delegate_end.rs`, `tools/test-serial.sh` |
| 4a | Built. `process_create` with its flag, `thread_create` with a target, `process_end`, `process_exit_info`, names, the limit of 32 | 1b, 3 | `process/mod.rs`, `services.rs`, `objects/mod.rs`, `reaper.rs`, `arch/x86_64/user.rs`, `syscall/process.rs`, `threads.rs`, `mod.rs`, `protocols/kernel-abi/` with its `arch/x86_64.rs`, `runtime/native/`, `tests/threads_negative.rs`, `delegate_end.rs`, new `delegate_negative.rs`, `tools/check-layout.sh` |
| 4b | Built. `process_install`, process and address-space handles in new messages | 4a | `syscall/process.rs`, `messages.rs`, `message_call.rs`, `objects/mod.rs`, `reaper.rs`, `process/mod.rs`, `protocols/kernel-abi/`, `runtime/native/`, `tests/msg_negative.rs`, `delegate_negative.rs`, `delegate_end.rs` |
| 5 | Built for images with a start record. The process builder maps the image and installs its grants. The case `delegate-spawn` exercises the library. | 4b | New `system/process/process-builder/`, `tests/kernel/`, new `tests/delegate_spawn.rs`, `Cargo.toml`, `tools/build-image.sh`, `docs/ARCHITECTURE.md` |
| 6 | Built. The case `delegate-smp` runs on four CPUs. | 5; ADR 0062 step 6 | `tests/delegate_smp.rs`, `tests/mod.rs`, `tests/proxy.rs`, `tests/hooks.rs`, `scheduler/mod.rs`, `arch/x86_64/paging/roots.rs`, `arch/x86_64/testing/programs.rs`, `arch/x86_64/testing.rs`, `arch/x86_64/cpu_start.rs`, `kernel/Cargo.toml`, `tools/test-serial.sh` |

Paths without a leading folder are in `kernel/src/`. A step with a new case also changes
`kernel/Cargo.toml` and `tools/test-serial.sh`. Each step updates the invariants that it changes.

For step 4a:

- `process::ended` reports a settled kill when a handle remains after `process_end`.
- Each thread stores its target's address limits at creation so `thread_start` can validate the
  entry and stack after the target has ended or gone.
- A created process owns its address space from publication. On failure before publication,
  `process_create` destroys its private space directly. A failed `spawn` releases its space
  through `objects::release` once the space is in the arena. Both paths use the same destructor.
- Count unsettled processes separately from live roots, because the reaper gives back the root
  slot before it settles the process.

For step 4b:

- Legacy `send` and `spawn` refuse process and address-space handles. Native transfers check
  in the transfer hold whether the referenced process ever started. A process that never
  started gives `Unsupported`.
- Check that the install target is created before borrowing its table, because the round
  already borrowed the caller's table. Check room for every handle. Use `objects::take_handle`
  for moves so wait set entries leave too. Wake sibling threads through `process::handles_changed`.
- Keep last-close links in the reaper. The walk stops at a process that still has handles
  and therefore has no link of its own. Clarify this in the comment on `reaper::link`.

The process builder shares the kernel's ELF policy, stack region, program page limit,
and address window. It fills each segment through a temporary writable mapping and
unmaps it before exposing the segment in the child. It checks grant owners and
record roles, maps the stack and the record, and creates the stopped first thread
before installing grants. The first thread takes the process name. Each batch of
up to eight distinct source values commits on its own and fills the next handle
values in the record. The kernel checks the handle capacity. Closing a stopped
target after a later failure releases earlier moves, and those source owners
remain empty. Copies retain their source handle. The builder closes the child's
address-space handle before it creates the thread and unmaps its writable view of
the record before starting it.

The builder keeps records up to 384 bytes at the top of the stack. Larger records
get a read-only mapping of their own. The builder refuses archived
1.0 images because `process_create` refuses 1.0 and delegated `thread_start` supplies
two arguments. Those images still start through `spawn` with their legacy registers.

**Step 4 of ADR 0061 splits in two.** Its first half brings 256 handles, 1,024 objects, and the
limit under `/disk`. Its second half, the end of a process in several holds, is step 2 here and is
built once, in the new order. Step 6 there needs both halves. For the first half this means:

- The end keeps its present order. The hold that takes off the last thread withdraws the rights of
  all new channel ends and wakes those who wait, also if a handle to the process exists. No later
  step withdraws them again.
- No array with one entry for each handle lies on a kernel stack.
- The heap in use with 1,024 objects is measured there.
- Its rows of tests are those of `fat-write` and `mem-negative` in ADR 0061. The row of `stop` with
  256 channel ends comes with step 2 here.

| Step | Can run beside |
| --- | --- |
| 1a | Everything |
| 1b, 4a | Only step 1a. ADR 0062 step 5a shares `arch/x86_64/`, and every other open step changes the interface crate, the runtime, or `process/`. |
| 2, 4b | ADR 0062 step 5a |
| 3 | ADR 0061 step 8. ADR 0062 step 5a shares `memory/mod.rs`. |
| 5 | Every step that changes neither the runtime nor `tools/build-image.sh` |
| 6 | Only step 1a, because ADR 0062 step 7 also changes `tools/` |

ADR 0061 step 8 needs step 6 there, and so step 2 here. The checks of `object_wait` and the wait
sets for a settled process come with ADR 0061 steps 5 and 6 if these are merged after step 2.

## Tests and evidence

No check waits for a time, compares durations, or relies on when a CPU or an emulator drops a
translation. Hooks in test kernels stop a thread, the reaper, or a change at a named place. The
counts of frames, objects, handles, kernel stacks, and heap memory are compared with the start of
each row. These rows carry the promises. Each step adds rows for its own refusals and races.

| Case | Check | Mistake that must fail it |
| --- | --- | --- |
| `delegate-spawn` | A program gets a memory object with an ELF file and three handles, and no file or directory. It builds and starts a child. The child reports each handle with kind and rights, and its table has exactly the listed ones. | A handle with the rights of its source. A process or address space handle left in the child |
| `delegate-spawn` | The same test program starts once by `spawn` and once by the loader. Both report all general registers, the alignment of the stack, the thread pointer, and the kinds of items. | One path that sets a register or an item differently |
| `delegate-spawn` | The creator is ended after each call and between the groups of a map. All counts come back. With a running child the same happens without the flag. With the flag the child still answers a third program. | A created process that lives on without a handle. A flag that is ignored |
| `delegate-negative` | Each row of the failures and of the states, and pairs of rows that apply together. Two handles that fail in different rows get the result that `channel_send` gives. All counts and tables are unchanged. | Two checks in the wrong order. A handle moved before the last check |
| `delegate-negative` | The creator makes two threads and starts one. Starting the other, creating a third, and installing a handle are `Busy`. | A way into a process that runs |
| `delegate-end` | An end by `exit`, by the last `thread_exit`, by a fault, by `process_end`, and by the last handle, each with a second cause before and after the first. `ExitInfo`, `ThreadExit`, and the old `wait` match the table. | A second reason that replaces the first. The code of the last thread as that of the process |
| `delegate-end` | The reaper is stopped before each step of the end. `process_exit_info` stays `Busy`. When `wait` returns, the frames are back although the handle still exists. | Settled before the teardown. A teardown that waits for the last handle |
| `delegate-end`, `stop` | The target ends during a map, protect, or unmap of 1,100 pages by another process. Protect is also stopped in its giving pass and before its final update. The teardown finishes, and a new process takes the freed root. The changer resumes, returns `NotFound`, and leaves the new page tables untouched. The same holds if a sibling has closed both handles to the target. A thread making a change in its own ending space gives it up before teardown. | A change that keeps the old root or only the ID of the address space. A thread that finishes the change |
| `delegate-end` | All six operations refuse a marked address space before its last thread stops, and again after teardown. Bad query and info output addresses and a map outside its object win over the ended state. Query, reserve, map, protect, and unmap wait at a live target. Two queries at an ending target wake before the changer resumes, including one with an absent output page. | An end that only marks at teardown, an early state check, a wait at the caller, or an end that leaves a waiter asleep |
| `delegate-end` | An unmap over two objects gives up after taking the first reference out of the target table. The reaper releases the second before the target settles. The changer releases the first before returning. When only the caller ends or a sibling closes both handles to a live target, map, protect, and unmap finish. | A double release, a leaked reference, or a partial change in a live target |
| `delegate-end` | A 1.0 program ends while its child runs and its parent keeps the handle. The child is ended, and the peer of an old channel sees the loss. Then `close` of the parent returns only when the grandchild is gone, while a hook keeps it from stopping. | A link that is lost when the parent has settled. The two changes for 1.0 programs in another form |
| `delegate-end` | A channel queue has the last handles to eight running processes. Closing the process that owns the reader waits for those processes to go away, including through a nested queue. Closing the reader directly returns while one process is held before stopping. A process can also drop its own last handle from its queue. | A process dropped with a queue that nobody waits for, or a close that waits for itself or for a process discarded outside teardown |
| `delegate-end` | Installing a channel reader removes the moved handle from its old wait set and wakes the waiting sibling, which gets `InvalidHandle`. | A move that leaves a wait set entry or a waiter behind |
| `delegate-end` | An install drops `READ` on a reader with a queued process and memory object. The peer sees closure, the memory is released, and the installer and target can go before the queued process finishes stopping. | A leaked queue reference, a release under the object lock, or a teardown link from the install |
| `delegate-negative` | Eight handles for seven free slots leave both tables and the output intact. A sibling that starts the target between the input copy and the commit makes the install return `Busy`. | A partial install or a stale target check |
| `delegate-negative` | Eight handles fit in the last eight slots and all eight returned words identify the moved handles in order. Invalid sources win over target state and an absent output page. State and capacity also win over an absent output page. The running caller cannot install into itself. | An omitted result word or a later refusal that takes precedence |
| `delegate-negative` | A creator installs a reader with a queued byte, then starts its child. The child receives the byte and echoes it to the creator, which uses the runtime wrappers. | Copying the reader or discarding its queue |
| `delegate-negative`, `msg-negative` | In native messages, a running process and a created address space travel with narrowed rights. A process that never starts and the caller's own address space are refused. The legacy paths refuse all four. | Wrong rules for what can travel |
| `msg-call` | A call carries both kinds in its request. The peer moves them back in a reply with fewer rights. | A request or reply that refuses a permitted kind or changes the object or rights |
| `delegate-smp`, four CPUs | Three threads of a child write a counter in shared memory. The child ends by `exit`, by a fault, and from outside. A hook keeps one thread from stopping, and the peer does not see `closed`. The hook lets go, the peer sees `closed` and clears the counter. It is still 0 when the child has settled. | Rights withdrawn when the threads are marked |
| `delegate-smp` | A loader unmaps, and then protects, a page of a child that runs on another CPU. A hook records the root in each request and holds back the answer. The root is that of the child. The call does not return, and the frame is not free, before the answer. In a second run the child ends while the answer is held back. | A request for the caller's root, or none for a protect. A frame that is freed too early |

Host tests cover the layouts of the records and the start record. They check each rule of its table,
cut a valid block at every length, and change every field. Unknown kinds and roles are accepted. The
plan of the process builder, from an image to a list of objects, maps, and permissions, is compared
with that of the kernel's loader.

[Invariants](../invariants.md) that change: C1 for the claim to the console. H4 and H7 for what
travels and what the last handle does. U2, U10, U11, and U12, because a creator loads programs too,
and U4, U6, and U9 for the start, the calls, and a change that is given up. O1 and O3 to O8 for the
states, the end, and threads in a created process. S5 to S7 for the end, waits at another address
space, and the limit of 32. G3, G4, and G5 for another address space and the shell. P7 for the
roots. X1, X2, R3, and R4 for handles that travel and for the children of `spawn`. R5 for the start
record.

**Checked for this record.** The present behavior comes from reading the kernel, the runtime, and
the records that the table names. Host tests cover the sizes and encodings of `ProcessRequest`, `ProcessCreated`, and `ExitInfo`.

**Checked in QEMU.** The case `delegate-end` runs the states and the end of a process, step by step,
and an archived 1.0 program with both changes. It also keeps an address space alive after teardown
and checks changes and waits that name another process's space. The case `delegate-negative`
checks production creation, address-space handles, validation order, rights, and limits.
A guest creates a child, maps its code and stack, installs a channel end, starts a thread,
and reads its reply and exit through the runtime. The case `stop` ends a process between
groups of its own mapping changes and has the row with 256 channel ends.
The case `spawn` compares the registers, the stack, the thread pointer, and each byte of the record with
this text, for up to four grants and for arguments of 0 to 256 bytes. The bytes above the record are 0. It also changes the record of a
program before its first instruction, and an archived 1.0 program reports its registers beside it.

The `delegate-spawn` case loads an archive image without a file or directory
handle, compares the two start paths, exercises grant batches and the maximum
record size, and checks cleanup when the creator ends. Its between-group test
maps the source image in a larger object because a valid program segment is
smaller than a single mapping group. An opted-in child answers after its creator
ends.

The `delegate-smp` case runs on four CPUs. Three ring-3 threads of a delegated
child increment a shared counter across `exit`, an unhandled fault, and
`process_end` while a hook keeps one thread from stopping. The peer observes
that its channel stays open until the held thread stops, then sees closure,
clears the counter, and observes 0 after settlement. A ring-3 loader on another
CPU unmaps and protects pages of a running child while a hook records the
confirmation root and holds back the answer. The confirmation names the child's
root, the call does not return and the unmapped frame stays allocated until the
answer arrives, and when the child ends during a held answer the changer still
waits for confirmation and then returns `NotFound`.

**Not checked.** The `smp-holds` case reaches the 63-reference release bound
with other transferable kinds. The process-handle queues in `delegate-end`
exercise the reaper links. The ARM64 column follows from the calling convention
and has not run.

## Sources

Read as public documentation, not tested.

- Zircon: [`process_create`](https://fuchsia.dev/reference/syscalls/process_create),
  [`process_start`](https://fuchsia.dev/reference/syscalls/process_start),
  [`task_kill`](https://fuchsia.dev/reference/syscalls/task_kill),
  [process object](https://fuchsia.dev/fuchsia-src/reference/kernel_objects/process),
  [program loading and `processargs`](https://fuchsia.dev/fuchsia-src/concepts/process/program_loading),
  [vDSO](https://fuchsia.dev/fuchsia-src/concepts/kernel/vdso).
- Fuchsia: [process creation](https://fuchsia.dev/fuchsia-src/concepts/process/process_creation),
  [`fuchsia.process`](https://fuchsia.dev/reference/fidl/fuchsia.process).
- seL4, [reference manual](https://sel4.systems/Info/Docs/seL4-manual-latest.pdf), sections 6.1 and
  9.2.
- Genode Foundations 25.05,
  [component creation](https://genode.org/documentation/genode-foundations/25.05/architecture/Component_creation.html).
