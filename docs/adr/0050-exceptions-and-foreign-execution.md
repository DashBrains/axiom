# ADR 0050: Exceptions and foreign execution

- Status: accepted
- Date: 2026-12-28

## Decision and scope

When a thread faults, it stops, and its state stays in memory that was reserved when the
thread was created. One handler at a time receives a report with a ticket. The first
valid answer to the ticket decides, and every other answer changes nothing. If no
handler resumes the thread, its process ends. Native programs get no Unix signals.

A process for foreign execution uses the same ports and tickets for its system calls. It
is bound to one port, and nothing it does reaches the native interface. The Linux
service uses this. This record also fixes the exit record and the error
`AuditUnavailable`.

| Part | Built by | Needs first |
| --- | --- | --- |
| Fault ports for threads and processes, reports, tickets, foreign processes, their memory, stop | Kernel work before the first static Linux program, Mechanisms stage | Shared memory, threads, wait sets, several CPUs, process control |
| Fault ports for jobs, and the policy for foreign execution | Jobs and quotas, Service boundary stage | The first row |
| Guards on ports and bindings | Revocation domains, Service boundary stage | The first two rows |
| Final exit record, then the first use of `AuditUnavailable` | Kernel interface candidate, then audit service, Service boundary stage | |

All of this is planned. [ADR 0044](0044-kernel-abi-version-and-entry-library.md) says
that the process decides the route of a trap, never the instruction.
[ADR 0045](0045-memory-objects-and-user-copy.md) defines the stages of a call and absent
pages. [ADR 0046](0046-handles-and-messages.md) defines moving and copying.

## Terms

| Term | Meaning |
| --- | --- |
| Fault port | A kernel object that hands out reports of stopped threads. Its kind has the number 22. |
| Receiver | The one handle to a port that has `READ` |
| Ticket | The number of one delivery of a report. It is a nonzero `u64` that is never used again until the system restarts. After the last number, every delivery fails with `OutOfMemory`. |
| Serving process | The process that holds the receiver of a foreign process's port, such as the Linux service |

## Fault ports

`fault_port_create` returns the receiver, with all four rights below.

| Right on a port | Allows |
| --- | --- |
| `READ` | Receiving reports, and everything that takes a ticket |
| `WRITE` | Binding the port, creating a foreign process on it, and waiting until it is closed |
| `DUPLICATE` | Copies without `READ` |
| `TRANSFER` | Sending a copy without `READ` to another process |

**The receiver never leaves its process.** A copy that asks for `READ`, and a move of
the receiver, return `AccessDenied`. A service makes its port itself and gives its
launcher a copy with `WRITE`. The port is **closed** for good when the receiver is
closed, loses `READ` by `handle_replace`, or is dead, or when its process ends.

A port handle without `READ` can travel in a message. A port refers to no handle, so a
queued one cannot be part of a cycle. A ticket counts only together with the receiver of
the port that delivered it.

### Binding

`fault_bind` binds a port to a thread, a process, or a job. Each has at most one
binding. The value 0 for the port removes the binding, also if there is none. The value
0 for the target means the caller's own process. The memory for a binding is part of the
target, so binding needs none.

A binding ends when its port closes and when its target ends. So a port made inside a
job cannot keep that job in memory. The binding carries the guards of both handles. If
one is dead, it counts as none from that moment. **A ticket is good only as long as the
binding that delivered it.** A dead guard, the end of the binding, or a kill of a job
that the thread is in makes it void at once, before the kernel has gone through all
threads. A process can change its own binding, so a manager that must see every
unhandled fault binds the job.

### Who gets a fault

The kernel goes outward once: the thread, its process, its job, and each job above. It
takes the next one that has an open port. If a handler passes the fault on, or the port
closes, the kernel goes on outward from there and never starts again. If none is left,
the process ends with the reason faulted.

A thread's own fault skips one port, the last on which the thread called `fault_receive`
with the result 0 or `Busy`. Otherwise a handler that faults would wait for itself. A
handler thread calls it once before it binds the port, so that its first fault is
covered.

A foreign process has only the port it was created with. The kernel has no timeout for a
handler, because a slow one and a hung one look the same. A thread whose fault nobody
answers stays stopped until its process is ended from outside, which always works.

## Reports

`FaultReport`, 72 bytes:

| Offset | Field | Size | Meaning |
| --- | --- | --- | --- |
| 0 | ticket | `u64` | |
| 8 | process | `u64` | The label of ADR 0046 |
| 16 | thread | `u64` | Label of the thread, from the same count. `handle_info` gives it for a thread handle. |
| 24 | address | `u64` | The address of a failed memory access, if flag 1 is set |
| 32 | instruction | `u64` | Where the thread continues if nothing is changed |
| 40 | detail | `u64` | Cause as the architecture reports it |
| 48 | event | `u32` | 1 fault, 2 system call, 3 start, 4 stopped |
| 52 | class | `u32` | For event 1, otherwise 0 |
| 56 | cause | `u32` | For class 1, otherwise 0 |
| 60 | access | `u32` | 0 unknown, 1 read, 2 write, 4 execute |
| 64 | flags | `u32` | 1 address is valid, 2 the process is foreign, 4 this report satisfies a stop request |
| 68 | reserved | `u32` | 0 |

The classes are those of [ADR 0047](0047-kernel-architecture-interface.md): 1 memory
access, 2 protection (a rule of the CPU other than the page tables), 3 invalid
instruction, 4 unavailable execution state, 5 arithmetic, 6 debug, 7 alignment, and 8
other.

| Cause of a memory access fault | Value | What resuming does |
| --- | --- | --- |
| No mapping at the address | 1 | Tries the instruction again |
| The mapping does not allow the access | 2 | The same |
| The page cannot be supplied, see ADR 0045 | 3 | Asks for the page again |
| The job that pays for the page has no room, see [ADR 0048](0048-jobs-and-quotas.md) | 4 | Asks for the memory again |
| The machine has no memory for the page | 5 | The same |

For a failed instruction, `instruction` is its own address. After a system call it is
the next one. A breakpoint instruction is class 6, and its address follows the CPU: the
next instruction on x86-64, and the breakpoint itself on ARM64. The `detail` is defined
in `abi::arch::<architecture>`. On x86-64 a fault has the vector in the lower 32 bits
and the error code in the upper. A system call has 0 for `syscall` and 1 for `int 0x80`.
On ARM64 it is `ESR_EL1`.

## Calls and records

| Call | Arguments | Right | Result |
| --- | --- | --- | --- |
| `fault_port_create` | None | None | Handle |
| `fault_bind` | target or 0, port or 0 | `ADMIN` on the target, `WRITE` on the port | 0 |
| `fault_receive` | port, pointer to `FaultReport`, pointer to `Registers` or 0, its size `u32` | `READ` | 0 |
| `fault_answer` | port, pointer to `FaultAnswer` | `READ` | 0 |
| `fault_memory_read` | port, ticket, address in the stopped process, buffer, length `u32` | `READ` | 0 |
| `fault_memory_write` | port, ticket, address in the stopped process, buffer, length `u32` | `READ` | 0 |
| `fault_stop` | port, thread label `u64` | `READ` | 0 |
| `process_exit_info` | process, pointer to `ExitInfo` | `READ` | 0 |

`fault_receive` never waits for a report. It can wait for a page of its output. Then it
starts again with the reports that wait at that moment, and returns `Busy` only if there
is none. A wait
set can wait until a port has a report, with `READ`, or until it is closed, with
`WRITE`.

`FaultAnswer`, 32 bytes, has in order: ticket `u64`, a pointer to `Registers` or 0 to
leave them unchanged, their size `u32`, which is 0 without a pointer, action `u32`, and
a reserved `u64`. The actions are 1 resume, 2 pass on, and 3 end this thread.

Action 3 is for foreign threads only, such as a Linux thread that exits. Action 2 is for
native threads only.

`Registers` belongs to `abi::arch::<architecture>`. Every field is a `u64`.
Floating-point and vector registers stay with the thread and are not in it.

| Architecture | Size | Fields in order |
| --- | --- | --- |
| x86-64 | 160 | `rax`, `rbx`, `rcx`, `rdx`, `rsi`, `rdi`, `rbp`, `rsp`, `r8` to `r15`, `rip`, `rflags`, `fs_base`, `gs_base` |
| ARM64 | 280 | `x0` to `x30`, `sp`, `pc`, `pstate`, `tpidr_el0` |

### Changing registers

| Field | Rule for an answer |
| --- | --- |
| `rip`, `pc` | Below the end of the address range. In a native process also the end itself, if it is below the canonical end of user addresses, because a report after the last instruction of the range shows it. Nothing can be mapped there, so running it is a fault. `pc` is a multiple of 4. |
| `fs_base`, `gs_base` | 0, or any address below the end of the range |
| `rsp`, `sp`, `tpidr_el0`, and the general registers | Any value |
| `rflags` | The program owns CF, PF, AF, ZF, SF, TF, DF, OF, AC, and ID. The kernel owns the rest. |
| `pstate` | The program owns N, Z, C, and V. Whether it owns more is open until ARM64 programs run. |

The kernel reports fixed values in the bits that it owns, so a new thread shows 0x202 in
`rflags` and 0 in `pstate`. It ignores what an answer has there and supplies the right
values on each return. So the registers of another thread, or those that a Linux signal
frame saved, are a valid answer. Any other wrong value is refused, and the ticket stays
valid.

### Failures

The rows follow the
[stages of a call](0045-memory-objects-and-user-copy.md#the-stages-of-a-call), and the
first one that applies wins. The rows for tickets and the stopped process belong to the
state of the objects. A call that waited for a page checks everything again in this
order. None of these results has an effect, except that `Busy` can change the port that
a fault skips. A report that could not be delivered stays at the port.

| Failure | Result |
| --- | --- |
| **Handles.** One is stale, dead, of the wrong kind, or lacks the right. | `InvalidHandle`, `Revoked`, `WrongKind`, `AccessDenied` |
| **Numbers, records, and own buffers.** A bad pointer, a length of 0 or above 8,192, an address and length that overflow, a size of registers that is not that of this architecture or not 0 without a pointer, an unknown action, a nonzero reserved field, a refused register value, or registers together with action 2 or 3 | `InvalidArgument` |
| **Ticket or label.** The ticket is void, or this port did not deliver it. The label names no live foreign thread of this port. The target of `fault_bind` has ended. | `NotFound` |
| **State.** Action 2 for a foreign thread. Action 3, or access to memory, for a native one. `fault_bind` with a foreign target. | `Unsupported` |
| `fault_bind` with a closed port, or a target that has a live binding already | `PeerClosed`, `AlreadyExists` |
| `fault_receive` without a waiting report, and `process_exit_info` of a process that still runs | `Busy` |
| **Memory of the stopped process.** Device memory at the address | `InvalidArgument` |
| A page that is not mapped, or does not allow the access | `AccessDenied` |
| A page that cannot be supplied | `PageUnavailable` |
| **Resources.** `fault_port_create`, a page of an output buffer or of the stopped process that must be copied first, or no ticket number left | `QuotaExceeded`, `OutOfMemory` |
| `fault_bind` of a port that has to be recorded, and there is no room for the record | `AuditUnavailable` |

## The life of a stop

The thread object owns the registers, the report, its links, and a stop request. A stop
therefore never fails for lack of memory. Threads wait at a port in the order in which
they stopped.

| State | Entered by | Left by |
| --- | --- | --- |
| Running | Start, or an answer to resume | A fault, a foreign system call, or a stop |
| Waiting at a port | The kernel stores registers and report and links the thread. | `fault_receive`, the end of the binding, or the end of the thread |
| Delivered | `fault_receive` writes the report and makes the ticket, in one hold. | `fault_answer`, the end of the binding, or the end of the thread |

A ticket belongs to the process, not to the thread that received it. It is void from the
hold in which the thread leaves the state delivered, or its binding ends. An answer
checks this when it takes effect, and a copy in every round. Every call that waits with
the ticket wakes up, whichever page it waits for, and then returns the first row of the
table that applies. A report joins the port in the hold in which the port becomes ready,
so a wait does not miss it.

| Race | Result |
| --- | --- |
| Two answers to one ticket | The first that takes effect counts. The second gets `NotFound`. |
| An answer against the end of the thread, process, or job | If the end comes first, the answer gets `NotFound`. If the answer comes first, the thread can run until the mark reaches it. |
| A fault against the end of its process | The first reason to end stays in the exit record. The thread leaves the port. |
| The binding ends while reports wait or are delivered, also by `fault_bind` with the port 0 | A native thread goes to the next handler outward with the same report and a new ticket. A foreign process ends. |

## Foreign execution

### Creating the process

`process_create` of [ADR 0063](0063-delegated-process-control.md) creates a process for
foreign execution with a port handle that has `WRITE`. The choice is fixed for the life
of the process. No mark in a program file makes it.

- The process never has a handle, an entry library, or start data.
- Its addresses start at 0x10000 or lower and end at the lower half, as ADR 0045 says.
  The last page of the range cannot be mapped, on both architectures. So the instruction
  after any system call still has an address that an answer may contain.
- The job of the process that creates it must have the policy bit for foreign execution,
  otherwise the call returns `AccessDenied`. Until jobs exist, only programs that the
  kernel itself started with this permission can do it.
- A closed port returns `PeerClosed`, and no process is created.

A new thread first makes a report with the event start. Its registers are 0, except for
the fixed values above. The serving process answers with registers. For a `fork` or
`clone` it uses those of the parent, with the result changed.

### System calls

A foreign `syscall` or `int 0x80` on x86-64, and `svc` with any number on ARM64, makes a
report of a system call. The registers are those that the CPU left after the
instruction. The serving process puts the result into them and resumes.

`sysenter` stays disabled, because it does not save where the program was. It arrives as
event 1, as does every other instruction that tries to enter the kernel. The kernel
checks the mode of the process before a call number.

A native process that uses `syscall`, before that is part of the native interface, gets
a fault of the class invalid instruction with the address of the `syscall`. `rcx` and
`r11` stay as the CPU changed them.

A foreign thread waits inside the kernel only for a page.

### Memory of the stopped process

`fault_memory_read` and `fault_memory_write` copy up to 8,192 bytes, all or nothing, by
the loop of ADR 0045. Every round checks the receiver, the own buffer, the ticket with
its binding, the state of the thread, and the range in the stopped process with its
permissions. A copy can therefore never reach a thread that was resumed. A mapping with
a dead guard counts as not mapped from the mark on. In the own buffer that is
`InvalidArgument`, and in the stopped process `AccessDenied`. If both ranges show the
same memory, the kernel still reads each byte once, and the bytes there are any mix of
old and new.

### Stopping a running thread

`fault_stop` asks a foreign thread for a new report. The call waits, without the lock,
until the CPU of the thread has left user mode, and a second caller waits as well. After
it returns 0, **the thread has made a report since the request, or makes one before its
next instruction in user mode.** Any report made after the request satisfies it, also a
fault or a system call that was on its way, and it has flag 4. One such report satisfies
all requests made before it. The request stays with the thread if the caller ends.

The call holds on to the thread and to the binding that was live at the request. The end
of either ends the wait. The kernel then checks the receiver first. If it is live, the
call returns `NotFound`, also when the CPU has left user mode in the meantime.

The kernel promises nothing beyond the answer to that report. Another thread of the
serving process can receive and answer it before `fault_stop` returns, and the program
then runs again. So the serving process keeps a list of its threads that asked, and this
rule: **a report that satisfies one or more requests is answered only when every thread
whose request it satisfies has agreed.** A single thread that asked can answer alone. A
report made before a request, without flag 4 or with flag 4 for an earlier request, is
answered under the rule for that report. The one for the request follows. The kernel
does not check the rule.

| The thread is | What happens |
| --- | --- |
| Running on a CPU | It enters the kernel and reports stopped, or what it did first. |
| Ready, or held back by a CPU limit | It reports stopped without running. |
| Waiting for a page | The wait ends, and it reports stopped. When it resumes, it needs the page again. |
| Waiting at the port or delivered, from before the request | The request stays. When the thread is resumed, it reports stopped before its first instruction. |

### Replacing the program

The kernel has no call that replaces all memory of a process at once. For `execve`, the
serving process does this while the calling thread is stopped. **One thread of the
service owns the answer to the calling thread, from before step 1 to the end of step
5.** Others can have copies with its ticket under way, but do not answer it.

1. It opens and checks the new program. A failure here is an ordinary error for the old
   program.
2. It stops every other thread of the process and ends it with action 3. Their tickets
   are now void.
3. It renews the ticket of the calling thread: `fault_stop`, and then an answer to the
   old ticket. The thread reports again without having run. Every answer and copy with
   the old ticket now fails, also one that waits for a page. Only the owner uses the
   new ticket.
4. It removes the old memory and maps the new program.
5. It resumes the calling thread with new registers.

A failure after step 2 ends the process, because the old program cannot go on.

**When the serving process ends**, its port closes. Then, or when the binding is dead,
every process bound to it ends, with the reason "serving process gone". There is no next
handler. A kernel worker does this for a limited number of processes in each hold, and
the port owns the work.

## Rules for the x86-64 entry

These bind the kernel, not programs. Sources are the [Intel
manual](https://www.intel.com/content/www/us/en/developer/articles/technical/intel-sdm.html),
volumes 2 and 3, and the [AMD
manual](https://docs.amd.com/v/u/en-US/24593_3.44_APM_Vol2), volume 2.

| Rule | Reason |
| --- | --- |
| Every entry clears AC and DF before ordinary kernel code runs. The saved values of the program stay. | Gates clear neither. AC set by a program switches off the protection of user memory from the kernel, and DF turns the direction of copies around. |
| The mask for `syscall` clears IF, TF, DF, AC, NT, and RF. | `syscall` clears only what the mask names. With NT set, `iretq` faults. |
| A debug trap at the first instruction of the `syscall` entry is handled on a stack of its own. | A `mov ss` just before `syscall` can delay a trap into the kernel, see [CVE-2018-8897](https://nvd.nist.gov/vuln/detail/CVE-2018-8897). |
| The kernel returns to a changed thread with `iretq`, never with `sysretq`. A fault of `iretq` ends the process, not the kernel. | On Intel CPUs, `sysretq` to an address that is not canonical faults in the kernel with the stack pointer of the user, see [Xen advisory 7](https://xenbits.xen.org/xsa/advisory-7.html). |
| The last page below the end of the canonical lower half stays unmapped, for native programs too. | A trap instruction there would save such an address. |
| `IA32_SYSENTER_CS` stays 0. | `sysenter` then faults on Intel. In long mode it is always invalid on AMD. |
| The breakpoint gate can be used from user mode. | Otherwise a breakpoint arrives as a protection fault, as today. |

## The exit record

`ExitInfo`, 56 bytes, is the exit record on every architecture. It can be read as long
as somebody has a handle to the process.

| Offset | Field | Size | Meaning |
| --- | --- | --- | --- |
| 0 | code | `u64` | Exit code, for reason 1 |
| 8, 16, 24 | address, instruction, detail | 3 `u64` | As in `FaultReport`, for reason 2 |
| 32 | reason | `u32` | 1 exited, 2 faulted, 3 ended through a process handle, 4 ended with its job, 5 serving process gone |
| 36, 40, 44 | class, cause, access | 3 `u32` | As in `FaultReport`, for reason 2 |
| 48 | flags | `u32` | 1 address is valid |
| 52 | reserved | `u32` | 0 |

Other fields are 0. A process is ended when its threads have stopped and its handle
table and address space are gone, whatever others or a device still hold.

[ADR 0063](0063-delegated-process-control.md) brings `process_exit_info`, before the
fault ports. Reason 3 is `process_end` and the end of the last handle. None of this is
built yet.

The old `wait`, which only x86-64 has, keeps its record with the vector until the break.
A breakpoint keeps 13 there, as today. It has no value for reasons 3 to 5 and reports
them as faulted with vector 255, which no x86 exception uses.

## `AuditUnavailable`

Error code 28, `AuditUnavailable`, means that the operation has to be audited and that
there is no room for its record. The operation had no effect.

- **Order.** It is the last check of all, after quota and memory, so a caller without
  the right learns nothing about audit. The kernel reserves the room in the hold in
  which the operation takes effect, never afterward.
- **Closed list.** [ADR 0053](0053-event-log-and-audit.md) lists the operations that can
  return it. They grant or widen authority, or are privileged changes. Resuming a thread,
  `close`, `handle_replace`, and `fault_bind` with the port 0 are not among them. A service that audits its own
  operations reports the same condition in its protocol, before it changes anything.
- **Never refused, in any mode.** Revoking a domain, killing a job, ending a process,
  and closing or narrowing a handle only take authority away. They never return this
  error, also not in strict mode. Room for one record, of the first revocation or end,
  is part of the domain, job, or process from its creation, if the policy of the job that
  pays for it asks for records. Otherwise the end is only counted, in the closest
  job at or above the paying one whose own end is recorded, or in the root if that job
  was killed before, see ADR 0053. The record waits there until
  audit has confirmed that it is in a store that survives the end of the audit service,
  and the object stays until then. Only a crash of the machine or a loss of power can
  lose it.
- **Old calls**, as ADR 0048 defines them, return `Unavailable` instead, because 1.0
  programs do not know code 28.

Until the audit work of ADR 0053 is built, no call returns this code, and no object keeps
such a record. From then on it is returned also while no audit service runs, when the
queue is full.

## Changes to earlier records

- ADR 0044: `fault_port_create` and `fault_bind` with the target 0 and the port 0 join
  the closed list of calls without a handle. The second acts on the caller only.
- ADR 0045: the lowest and the last address of a foreign process. A void ticket is one
  more event that ends a wait for a page.
- ADR 0046: `HandleInfo` has a label for a thread handle too. After the last label,
  creating a process or a thread fails with `OutOfMemory`. A send that moves the
  receiver of a port returns `AccessDenied`.
- ADR 0047: numbers for the fault classes, and the replacement of
  `ExitStatus::Faulted(u8)`.
- [Axiom design](../DESIGN.md), section 17: strict mode does not refuse what only takes
  authority away.

## Alternatives

| Alternative | Why not |
| --- | --- |
| Unix signals for native programs | They interrupt a thread at any point and run code on its stack. Every library would have to expect that. |
| A handle for each stopped thread, as in Zircon | [Its handle](https://fuchsia.dev/fuchsia-src/concepts/kernel/exceptions) resumes the thread when it closes. Here each Linux system call would create and close a handle. |
| A receiver that can move | While it is in a queue, nobody could answer the reports that were delivered. |
| A single step in the answer | Its first user is the debugger for Linux programs. The reserved field has room. |

## Consequences

- **A handler does not help a system call.** A call with a buffer on a stack page that
  does not exist yet returns `InvalidArgument` and raises no fault, so a program touches
  the page first.
- A native process can stop itself for good, for example with a handler that waits for a
  lock of the stopped thread, or a thread that serves several ports. A handler that must
  survive belongs outside.

## Open decisions

| Decision | Owner | Deadline |
| --- | --- | --- |
| A start of a foreign thread without entry and stack, and threads in a foreign process that runs | Kernel work before the first static Linux program | With that work |
| Floating-point and vector registers of a stopped thread, for `fork`, signal handlers, and debuggers | Threads work for the format, first static Linux program for the call | Before the candidate |
| One port for each foreign thread, and a call that answers and receives | Linux routing record, from measurements | Before the candidate |
| Bits of `pstate` that ARM64 programs own beyond the four | ARM64 user mode | Before the freeze |
| `syscall` for native programs | Kernel interface candidate, see ADR 0044 | In the candidate |

ADR 0063 has settled the calls that create a process and a thread, the right that ends a
process, and the end of the last thread.

## Invariants, tests, and evidence

[Invariants](../invariants.md) that change: U4 and I8, for changed registers and the
second entry. U6, for foreign traps. U8, because a fault can be repaired. I6, for the
breakpoint gate and new vectors. S4, S5, and S6 for stopped threads. O4 and R4 for the
end of a process. A5 stays, because a fault allocates nothing.

Each row of the failure, race, and stop tables gets a test, on four CPUs where it is a
race. The table lists what goes beyond them.

| Test | Shows |
| --- | --- |
| A stack grows through a handler in the same process. Each class of fault without a handler. | Class, cause, and address are enough. `ExitInfo` has the detail, and the old `wait` shows the old vector. |
| Handlers at the thread, process, and two jobs, each passing on or closing its port, and one port bound at two levels | Each level once, outward |
| A handler faults after its only call of `fault_receive` returned `Busy`, and after one on another port returned `AccessDenied` | The next handler outward gets the fault |
| Start and `fork` with 0x202, with a parent's `rflags`, with every kernel bit changed, with bases of 0, and with TF set and cleared | Accepted. User mode always runs with interrupts on and without I/O rights. |
| Every instruction that can enter the kernel, from a foreign and from a native process, with TF, NT, AC, and DF set, after `mov ss`, and from the end of the last page that can be mapped | The stated report or fault, and no native effect. An unchanged address is accepted in the answer. The kernel goes on. |
| A copy waits for a page of either range while its ticket is answered, the thread ends, or the binding ends by a dead guard, a kill, or `fault_bind` | With a live receiver `NotFound`, also if the page never arrives, and no byte is written. An answer gets it too, before the worker has reached the binding. If the receiver is dead as well, `Revoked`. |
| `fault_receive` waits for a page of its output with two reports at the port, and another thread takes the first | It delivers the second |
| A copy waits for a page, and the guard of the mapping in the stopped process is revoked, and in a second run that of the own buffer | `AccessDenied`, then `InvalidArgument` |
| `fault_stop` waits for a thread on another CPU, and the binding ends | `NotFound`, never 0 |
| Two callers stop one thread while it enters a system call and a third thread receives and answers, with and without an older report | Both return after the CPU has left user mode. The new report has flag 4. With the rule of the service, nothing runs before both agree. The same holds if the second asks while a report with flag 4 for the first is delivered: that one is answered first, and another follows. |
| `execve` with three threads: one running, one waiting for a page, one delivered. A copy waits with the old ticket of the caller, and another thread of the service wants to answer it before step 3. The load fails before and after step 2. | The old program goes on, or the process ends. No old ticket works, and the copy writes nothing. |
| The serving process is killed at each point of a system call and of `execve` | Every foreign process ends, and nothing leaks |
| Audit without room: an operation on the list, one off the list, a revocation, and a kill | `AuditUnavailable` with no effect for the first. The others work, and their records arrive later, also if the audit service ends just after it took one. |

A compile check confirmed the record sizes and offsets. Nothing else here has been built
or run. This record extends ADRs 0041 and 0044 to 0047. It revisits
[0011](../archive/adr/0011-processes-and-reclamation.md).
