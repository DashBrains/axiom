# Axiom architecture

This document describes Axiom as built. See [DESIGN.md](DESIGN.md) for the target,
[status.md](status.md) for current limitations, and [invariants.md](invariants.md)
for the rules the implementation preserves. [The ADR index](adr/) records
design decisions. [The archived ADRs](archive/adr/) record the decisions behind
the 0.5 prototype.

## Components and trust boundaries

Axiom boots on x86-64 under QEMU q35. One privileged Rust kernel runs
separately mapped ring-3 programs. The kernel still runs the VFS, the RAM and
FAT32 filesystems, the PCI and VirtIO drivers, the ELF loader, and the serial
recovery shell. A supported UEFI framebuffer shows x86-64 boot logs and
the panic message. [Framebuffer emergency output](adr/0057-framebuffer-emergency-output.md)

On ARM64 QEMU `virt-8.2`, Axiom's UEFI loader boots an EL1 kernel with an
interim handoff. That kernel initializes its stack and vectors, prints over
PL011, and can report and return from a breakpoint. Its test images also
report panic and exit QEMU. The common boot sequence requires memory and
paging support, so the canary uses a short architecture entry (ADR 0054).

| Component | Responsibility |
| --- | --- |
| Kernel | Frames and page tables, faults and interrupts, scheduling, kernel objects and handle tables, channel queues, syscall dispatch, and user-memory validation. |
| ARM64 loader | Validates the kernel ELF from the loader volume, loads and relocates it, exits UEFI boot services, and passes the handoff header. |
| Kernel-linked libraries | Path and node operations, RAM and FAT32 filesystems, archive and ELF validation, PCI enumeration, and the VirtIO transport and drivers. Their source directories do not determine their privilege. |
| User runtime and programs | A `no_std` runtime with syscall wrappers, a user shell, and static ELF utilities. `fetch` runs HTTP, TLS, and certificate validation in its own process. |
| `wcd` | A user process that counts lines, words, and bytes from a handle a client transfers over a channel. |
| `netd` | A user process that owns a granted frame handle. It handles Ethernet, ARP, IPv4, ICMP echo, DHCP, DNS, and outbound TCP. It exposes a versioned channel protocol and carries application bytes over connection channels. |
| Host tools | Build the UEFI image, boot archive, and data disks, run QEMU and its test peer, and generate release notices. |

The kernel network boundary is the `NetDevice` handle. The driver polls the
VirtIO NIC and copies frames between user memory and kernel-owned buffers.
`netd` receives that handle with read and write rights and cannot delegate it.
The block driver polls requests for the kernel filesystem through kernel-owned
DMA buffers. QEMU's user networking provides Internet access in
`tools/run-qemu.sh --internet`. Automated network cases use the controlled
`netpeer` instead.

The x86-64 root job ledger observes object and thread backing, memory-object
frames, private address-space tables and range storage, and loader buffers.
The ledger follows backing through preparation and reclamation. Existing
admission checks still govern allocation. [ADR 0067](adr/0067-root-job-accounting.md)
describes the ownership and the frame recount.

On x86-64, the heap starts at 4 MiB. Allocation owners can grow it in 256 KiB
groups of mapped frames before publishing their work. They share one
RAM-based cap. Frame promises, heap growth and ordinary page tables leave
room for kernel work. [Kernel heap backing](adr/0069-kernel-heap-backing.md)

## Execution and authority

Common kernel code calls the target-selected interface in
`kernel/src/arch/mod.rs`. The x86-64 implementation owns page-table entries,
machine registers, and interrupt and trap entry. The scheduler selects a live
address space and prepares user entry through that interface. Syscall dispatch
receives a call number and ordered arguments. User faults have architecture-neutral
classes. The x86-64 adapter supplies the vector carried by the current wait record.
[Kernel architecture interface](adr/0047-kernel-architecture-interface.md)

The kernel owns physical frames and page tables. Each process has a separate
user address space and shares the supervisor-only kernel half. Everything a
program can use is a memory object: a fixed number of cleared pages with a
reference count. An address space records which object each of its ranges shows,
and each mapping keeps its object alive. Its immutable limits bound user
addresses, including syscall buffers and thread entry. Native processes use
the 1 GiB window. On x86-64, foreign processes and wide test spaces use the
range from `0x10000` to the last page below 2^46, exclusive. The root and private descendants are bounded by grantable frames and job charge,
with exact preflight and bounded build and teardown holds. The loader validates static ELF segment
ranges and permissions, maps each segment and the stack as objects of their own,
and reserves a guard page below the stack. It rejects writable executable
segments. A note in the program file
names the kernel interface version the program was built for. The image packer
and the loader read it with the same parser and refuse a version they do not
serve. [Kernel ABI version](adr/0044-kernel-abi-version-and-entry-library.md)

The x86-64 kernel keeps one root job ledger under the object lock. It tracks
live and reserved object slots, boxed records, and the metadata and storage
owned by address spaces and threads. The existing ABI and capacity checks
remain in force. [Root job accounting](adr/0067-root-job-accounting.md)

On x86-64, a pass that removes access asks the CPUs that have or are loading
the target root to drop their translations. The caller reloads its own root if
it still has the target loaded and another CPU removed any group. The range
stays marked and its frames stay owned until all replies arrive. Device register withdrawal uses
the same confirmation before reset. [Several CPUs](adr/0062-several-cpus.md#taking-access-away)

The scheduler runs up to 32 user threads, 16 of them in one process, and a kernel
thread that runs the cooperative executor and idle
loop. The 100 Hz local APIC timer preempts only ring 3. Blocking kernel paths switch
explicitly and release their locks before switching. A CPU claims the thread that it runs, and
drops the claim in the last step of the switch away from it, so no other CPU can take the thread
or free its stack before that. A user fault stops the thread on its kernel
stack. The kernel routes the report to its thread binding and then its process
binding. A handler holds a ticket for one delivery. It can resume the thread
with checked registers or pass the fault outward. With no port left, the
kernel ends the process. ABI 1.24 adds foreign processes on x86-64. An authorized
caller passes an open fault port with `WRITE` to `process_create`. The foreign
process starts with an empty handle table, the wide address range, and no entry
library. Each new thread reports a start event before running user code, and
every `int 0x80` or `syscall` enters the port as a system call event without
checking native call numbers. On x86-64 each CPU has its own `syscall` entry
stub in `IA32_LSTAR` and its own stack block updated beside `RSP0`, builds the
same frame without `swapgs`, and returns through the single `iretq`; native
threads executing `syscall` receive an invalid-instruction fault at the
instruction address with `rcx` and `r11` left as the CPU changed them. Its
serving process can create threads while it runs, resume
stopped threads with checked registers, or end a stopped thread with action 3.
ABI 1.25 also lets the receiver copy up to 8,192 bytes to or from the stopped
foreign process with its ticket. Each round checks both address spaces under
the object lock before moving bytes.
ABI 1.26 adds `fault_stop`. A receiver requests a report by thread label.
On success the foreign thread has made a new report or makes one before
its next user instruction. The kernel waits for confirmation only from the
CPU that claimed the thread. Each CPU restores its I/O ports from the
running thread's scheduler slot and checks the full process identity. It
then checks for a pending request before returning to user mode.
If the port closes or the serving process ends, each foreign child ends with
reason 5 and settles before its server settles. The library `kernel/fault-port/`
owns the report order and the per-port ticket tree. Each thread reserves its
links when it is created. [Exceptions and foreign execution](adr/0050-exceptions-and-foreign-execution.md)

Kernel locks are ticket locks, which CPUs get in the order in which they asked. Each lock
has a rank, and a CPU takes them only in rising order. A debug build checks the
order and checks that a handler takes only a source lock with IRQs masked.
A switch and the return to user mode require all locks to be released.
[Invariant A6](invariants.md) has the present locks.

On x86-64 the boot CPU starts up to seven more CPUs from the MADT. Each secondary CPU
uses its own guarded idle stack, TSS, emergency stacks and local timer. The task register identifies
the CPU after it loads its TSS. All started CPUs take user threads from nonmoving 16-slot scheduler slabs
through a shared FIFO runnable queue. Each CPU claims a thread by its
generational place until it has saved its state and switched off its stack. Each secondary CPU runs on its own idle stack
when it has no user thread to take. The boot CPU also runs the kernel executor,
takes device interrupts, and advances the clock. The kernel uses
vector 242 for nudges and NMIs to halt its peers for a panic or reboot. Reboot retries
failed NMI sends for up to 10 seconds. Once it has sent every needed NMI, it can shut down
assigned devices and reset even if a peer never acknowledges. See [Invariant I5](invariants.md).
The crate `cpu-state` has the claims of threads, the mask of idle CPUs, and the page tables that each CPU
uses or is about to use. The kernel looks at the last ones before it frees the page tables of a program.
The crate also has the request and reply counters for access removal. A page-table entry changes
in one atomic operation, because the page walker of another CPU can set bits in it meanwhile.
[Several CPUs behind one kernel lock](adr/0062-several-cpus.md) has the design for more CPUs and
names what is built. A thread that has to stop adds nothing in a later hold of its call, and an ended process
gets no thread. [Invariants I4, I7, S4, and U9](invariants.md) have the present rules.

The threads of a process share its address space and handle table. The
table grows on the kernel heap in slabs of 256, up to a temporary cap of
1,024 slots per process and per kernel table. Each process lock owns its table
and admission mark. The root job pays for the stable control and the slabs.
Global table rounds enter under `OBJECTS`. Eligible native byte-only
channel rounds use the running thread's table under Process and its cached
binding to acquire Space and Pair. All programs together have 2,048 objects. A program
creates a thread, starts it with an entry address, a stack, a thread pointer, and two
arguments, and waits for its end. The program supplies the stack, and its runtime does that
for threads that run a closure. When the last thread
leaves with `thread_exit`, the process ends with code 0. `exit` and an unhandled fault end all
threads. A thread that no handle names keeps running, but one that was only created
stops with its last handle. Each thread has a kernel stack of 16 KiB and a save area
of 528 bytes with both segment bases. Both are reserved at boot, 528.5 KiB for all 32.
Thread creation also reserves a separate record for fault reports and registers on
the kernel heap. It is freed with the kernel stack slot.

ABI 1.20 adds `process_create`, `process_end`, and `process_exit_info`.
A creator gets handles to a stopped process and its empty address space in one hold.
It can map code and a stack, then create and start its first thread. A process handle
limits the rights of threads made with it. Another process can create a thread only
before the first start for a native target, or while the target runs if it is foreign. ABI 1.21 adds `process_install`, which uses `WRITE` on a stopped native
target to install a batch of up to eight handles in one hold before the first start,
and refuses a foreign target with `Unsupported`.
At most 128 processes have an address space, which includes created and ended processes
until their address space is gone. `spawn` shares this limit and gives its caller a read-only process handle.
[Delegated process control](adr/0063-delegated-process-control.md)

The end of a process marks its threads and its address space. Each marked thread
leaves its wait, unwinds its system call, and stops at the return to user mode.
A mapping change finishes if its target lives. It gives up at the next hold if
its target has ended. All waits use one loop in `objects::wait`, which
checks a condition and registers the thread in one hold of the object lock. The
reaper in `objects::reaper` runs on the kernel thread. It frees the stacks of
stopped threads. When the last thread of a process has stopped, the reaper takes the
process apart, whether handles to it exist or not. First the devices that it drives are
stopped, one in each step. Then every channel end loses the rights of the process, in one hold. Then its wait sets give up their entries. Then each step
tells those who watch one end, or closes one other handle. The reaper frees the
address space's page tables and mappings last. A handle or an unfinished change
can keep the empty object alive. Then the process is settled and `wait` returns.
Ended processes get one step each in turn. The reaper also finishes queues
left by marked threads before their process starts teardown. A settled
process keeps its label, name,
and exit record. `process_exit_info` reads that record. The last process handle ends
the process by default. A running process whose creator set the flag can continue
without a process handle. [Threads](adr/0059-threads-thread-local-storage-and-vector-state.md)

A program may use the x87, SSE, and SSE2 registers. A switch saves those of a
user thread that leaves and has not stopped, and loads those of a user thread
that comes. The kernel thread has none. A new thread starts in a fixed state.
AVX is off. The kernel itself is built without these registers. The programs in the
boot archive are built for the target `x86_64-axiom-user` in `runtime/targets/`, which
has them, with `core` and `alloc` from the library source of the pinned toolchain. Each
records the ABI version of its kernel, so no earlier kernel since 1.1 starts one. A 1.0
kernel ignores the record, and the program faults at its first SSE instruction. The switch also loads the thread pointer, which
is the base of `fs`. `thread_set_pointer` changes it. The selector registers `ds`,
`es`, `fs`, and `gs` are not part of the kernel interface and read as 0 after a switch.
`VectorState` in `abi::arch::x86_64` is the provisional record for stored
registers. No call uses it yet. [Invariant I7](invariants.md)

User programs enter the kernel through `int 0x80`. Every entry on x86-64, also a fault or an
interrupt, saves all general registers in the same frame, and every way back to a program goes
through one return. There the thread looks last whether it has to stop. If the CPU refuses the
return, only the process ends. `arch/x86_64/entry.rs` has this code, and
[invariants I8, U4, and S4](invariants.md) have the rules.

A system call checks its handles, buffers, and objects and takes effect in one hold of the object lock. It
copies through the kernel's own mapping of physical memory and never uses a user address. If a page of a
buffer is absent, the call releases the lock, waits, and checks everything again. So another thread of the
program can change a buffer or close a handle meanwhile, and the call sees it. Each byte is copied by one
instruction, and the kernel looks only at the copy, so the program can also change a buffer in the middle of
it. File calls and frame sends do their device work outside the lock, on kernel buffers.
[Memory objects and user copy](adr/0045-memory-objects-and-user-copy.md)

A program built for the current provisional ABI can create memory objects and map, reserve,
protect, unmap, and query ranges of the address space named by its handle. These calls are
provisional, and a program of version 1.0 gets `InvalidArgument` for them. A large
creation, map, protect, or unmap works in groups and gives up the CPU between them.
The range stays marked until the change completes or the target is torn down.
Map and protect check the target's table budget before marking the range. A
change that needs table 516 returns `OutOfMemory`. Unmap skips reservations
and keeps empty tables until teardown.
Another call that touches it waits at the target address space. A page fault
also waits there if the finished change allows the access. A creator uses the
address-space handle from `process_create` to call these operations on its child.
A protect first takes the lost access away in the whole range, and then gives
the new access. A memory object can be granted in a message or at spawn. Both processes
can map the same frames. The mapping's maximum permissions derive from the
receiver's handle.

`address_space_protect` changes the permissions of any mapped range, up to the
maximum that each mapping was made with. No page is ever writable and executable at
the same time. A program that generates code writes it, and then changes the range
to read and execute. `arch::synchronize_code` is the one place for the cache
maintenance that must come before a page becomes executable. It is empty on x86-64,
because the caches there follow every write and the return to the program
serializes the CPU.

The kernel resolves
opaque handles in the caller's table and checks slot, generation, object
kind, and rights. Handles are identifiers and never encode kernel pointers.
Duplication, transfer, and process creation can reduce rights. A grant in an
old message or at spawn requires both `DUPLICATE` and `TRANSFER`. A 1.0 program
that asks for `DUPLICATE` also grants any `TRANSFER` the source holds. A current
program names every right. The object arena tracks references and releases
resources on last close. Closing one handle
leaves other valid references intact.

A child receives only its listed grants. The read-only process handle from `spawn` lets its
parent wait. For a child of `spawn`, closing the last handle or destroying the parent ends
the child and releases its resources. When
`close` returns, the child is gone, and so is every process that only the child kept alive.
With `spawn`, programs have one argument byte string and up to four positional grants.
The ABI fixes the stack size and program page budget. A program can also use
`system/process/process-builder` to check an ELF image, create a stopped process,
map its segments, install grants, and start it. The kernel and the builder share
the native ELF policy. [Delegated process control](adr/0063-delegated-process-control.md)
describes the calls and the lifetime of a created process.

A program that says `extern crate alloc` uses the heap of `runtime/native`. The heap
starts empty and gets its memory in segments. Each segment is a memory object that
only its mapping keeps alive.

| Property | Value |
| --- | --- |
| Growth | 64 KiB, or a quarter of the segments in use if that is more, or what the request needs if that is more. If the kernel refuses that size, the heap gives its empty segments back and asks for exactly the pages that the request needs. |
| Return | A segment with nothing in use goes back to the kernel at once. The heap keeps one empty segment that is not larger than the next growth, so a program at the edge of a segment does not make calls for each allocation. |
| Limit | 64 segments, so that one program does not take all objects. A heap of large segments never gets there. One that could only get small segments can. There is no other limit of its own. Free frames, free addresses, the 256 ranges of the address space, and the 2,048 objects that all programs share also limit it. |
| Failure | `try_reserve` and the like return an error. Other allocations panic, which ends the program with status 101. At the object limit no segment can be added, and the ones that exist still work. |
| Threads | One mutex guards the heap. A contender parks on a private atomic word. |
| Handles | One, for the address space, from the first segment on. The threads of the runtime use the same one. Growing needs one more for the time of the call. |
| Cost | An allocation tries the free pieces of each segment in turn, and freeing looks for its place among them. The time of one operation grows with the number of free pieces. |

`thread::spawn` in `runtime/native` runs a closure as a thread, and `join` waits for it and
returns its value. The runtime offers `Mutex`, `Condvar`, and `Once` on private atomic words.
An uncontended mutex uses only user-space atomics. A condition wait releases and reacquires its
mutex, and callers check their predicate again after every return.

| Property | Value |
| --- | --- |
| Memory | One reservation for each thread, which takes two of the 1,024 ranges: a guard page without memory, a stack of 64 KiB, the block of its thread-local variables, and 64 bytes at its thread pointer. One memory object backs all of it but the guard page. |
| Return | After the thread stops, `join` takes its result and unmaps its range if its closure returned and the worker released its reference to the result. |
| Without a join | A dropped handle detaches the thread. The thread keeps its handle slot until a later spawn, join, or handle drop finds it stopped. The last reference owner destroys its unused result in place. A stack stays mapped if cleanup never runs or the worker exits before releasing its result. |
| Failure | A start fails with `OutOfMemory` without a free thread, handle slot, object, range, or address. The closure is dropped, and nothing of the thread stays. If only the heap has no memory for the closure or its value, the program ends as for every other allocation. |
| End of the program | A panic, an `exit`, and a fault in one thread end the program, and so does the return of its first function. Nothing of the other threads is dropped. |

**A new program** finds its handles and its arguments in a start record, with the
record's address in `rsi`. The kernel and the builder use `abi::start` to write it.
`spawn` puts its record at the top of the stack. The builder puts records
of up to 384 bytes there and uses a read-only mapping for larger records. `runtime/native`
reads the record before calling the program's main function. ABI 1.16 adds this. A program of version 1.0 finds them in its registers instead. Programs of 1.1 to 1.15 did so too,
and this kernel refuses them. The version in its note decides, for `spawn`, for the
services, and for the shell. [What a program finds at its
start](adr/0063-delegated-process-control.md#what-a-program-finds-at-its-start) has the format.

**Thread-local variables** have a template in the ELF segment `PT_TLS`. The loader checks
that segment and maps nothing for it. The linker script of each program reserves the block
of the first thread and the 64 bytes at its pointer in `.bss`, and writes the place, the
sizes, and the alignment of the template into `.rodata`. The entry code copies the template
and sets the thread pointer before other Rust code runs. For a later thread, `spawn` copies
the template into new pages, which are 0. `runtime/native/thread-block` has the layout as
pure functions, for x86-64 and for ARM64. A program without such variables has only the 64
bytes and sets its pointer with one call. There are no destructors for these variables.

`netd` does not use the heap. Its state is one static value, so that a client
cannot make the network service run out of memory.

## Files and channels

A pathname syscall starts with a directory handle. The kernel VFS validates
and resolves the path beneath that base, then calls the backend through
`vfs::FileSystem`, which takes node IDs and single names. An open file object
pins its node and holds the offset and append mode shared by duplicated
handles. Reads and writes on that object need no fresh pathname lookup.
They take its turn before the namespace and disk turn. Both turn queues
hand ownership directly to the earliest waiter. The shell and reaper have
distinct positions in the disk queue. The reaper closes one file or directory
per grant. Its other jobs can advance while it waits for that grant. A read
releases its turns before a pager wait.

The kernel mounts the data disk's FAT32 volume at `/disk` under its RAM root. At most 128
files and directories are open there at once, for all programs together.
The RAM and FAT32 backends share the node interface. On-disk updates use
documented write and sync ordering. A creating or truncating open reserves its
object and handle slots before changing the volume. An ended open returns
both slots, unpins the node, and syncs any completed change in its disk turn.
A namespace change and its sync share a turn. A growing FAT32 truncate
prepares zeroed clusters in separate disk turns under one file turn, then
publishes the new size and syncs in its final turn. A mark before publication
takes cleanup turns to give the clusters back. The shell keeps its disk turn
through reset. The kernel mounts an unclean FAT32 volume
read-only. The VFS and the raw syscall ABI both expose filesystem operations
in this release.

Channels are pairs of kernel endpoint objects with bounded queues. The old
operations copy up to 256 bytes and grant up to four handles per message.
Their receive blocks for a message or peer death. The boot services use
the new channel operations.

ABI 1.5 also provides `channel_create`, `channel_send`, `channel_receive`,
and `handle_info`. The creator chooses limits up to 8,192 bytes and eight
handles. Each end has four queue slots and one handle with the right to
receive. A transfer can move the reader. Copies can grant a subset of the
source rights without granting the receiving right.
The kernel allocates nonempty payloads on send, charges the destination
channel's job, and records the direct sender's process label. The new
receive returns immediately if its queue is empty.
Reader loss detaches that end's unread messages with their queue backing.
The closer frees the payload buffers and then releases the queued
handles, including any child queue. Each queue keeps its backing charge
until that backing is freed. An empty queue stays with the endpoint
until its last reference goes.
The other end can still
receive while a writer remains. `handle_info` reports kind, rights, and, for a
channel, limits and reader loss.

ABI 1.6 adds `channel_call`. The caller's endpoint tracks up to 16
outstanding or abandoned request IDs. The endpoint's job pays for its
table. The caller's process owns the thread's charged record, reserved
reply buffer, and handle slots. Pair guards access to the record. A
fitting reply goes directly to that reservation and can arrive while
the ordinary queue is full. A failure
after the request is queued returns `OutcomeUnknown`.

On a warm byte-only call with an idle prepared endpoint reference, Process
and Space validate the request and Pair guards the commit. The kernel
publishes the call, links its first wait, and wakes the server in that
Pair hold. Other starts use the arena's global validation and commit.

ABI 1.7 adds `thread_self`, `thread_create`, `thread_start`, `thread_exit`,
`thread_wait`, and `thread_set_pointer`. A handle to a thread cannot be sent or
granted. Several threads can call or wait at one endpoint, and each message or reply
goes to one of them. ABI 1.20 extends `thread_create` with a process handle
and a name.

ABI 1.8 adds `device_info`, `device_assign`, and `device_wait`. A handle to the devices
root lists every PCI function of the boot scan and assigns one of them. The result is a
device object for one use. Its handles can be copied and sent. The kernel thread resets
the device, one short step in each turn, and `device_wait` returns when it is ready or
stuck. A device is stuck if it does not confirm its reset. It then stays out of use until
another `device_assign` succeeds. The registry in `devices/` has the only copy of this
state. Only test images make a handle to the root. [Device access from user space](adr/0060-device-access-from-user-space.md)

ABI 1.9 adds `clock_read` and `clock_info`, which need no handle. The monotonic clock is the
tick count in nanoseconds. The wall clock is the monotonic clock plus one offset, which
`devices/` computes from the hardware clock at boot. `ticks` and `time` read the same two
clocks. The deadline of `channel_call`, `object_wait`, `thread_wait`, `device_wait`, and
`wait_set_wait` is a time of the monotonic clock. A program that has to call again after a wake uses the same
deadline again. The kernel counts deadlines in ticks and rounds each one up once.
[Clocks and deadlines](adr/0061-atomic-waits-wait-sets-timers-and-clocks.md#clocks)

ABI 1.10 adds `atomic_wait` and `atomic_wake`, which need no handle. A thread sleeps while a word of
four bytes in its memory holds a value that it names, until another thread wakes it. The kernel
compares the word and registers the thread under Space for a private wait or
under `OBJECTS` for a shared wait. A private wait meets wakes in the same
program at the same address. A shared wait meets wakes at the same offset
from every program that maps the object. A wake chooses
its threads and returns their number. A chosen thread returns 1, even if its deadline passes or its
mapping goes before it runs. If it has to stop, it passes the wake on.
The end of the mapping ends the wait. Private wait records live in thread slots
and link to their address space. Shared records live in thread objects and link
to both their address space and memory object. Neither form allocates.
`objects/word.rs` works on these lists, and `syscall/atomic.rs` has the calls. The
locks of the runtime use private waits.
[Waiting for a word](adr/0061-atomic-waits-wait-sets-timers-and-clocks.md#waiting-for-a-word)

ABI 1.11 adds `object_wait`, which waits for conditions of one object until a deadline. A
channel can be readable, writable, or closed. A process, a thread, and a device can be
settled, which a process is when its handles and its memory are gone. The call returns the
conditions that hold, takes nothing, and only says that
another call is worth trying. It replaces `channel_wait`, whose number stays unused.
`objects/conditions.rs` has one table that says when each condition holds, which right it
needs, and where the changes that make it true wake the thread.
[Conditions](adr/0061-atomic-waits-wait-sets-timers-and-clocks.md#conditions)

ABI 1.12 adds wait sets, with which a thread waits for many objects at once. A program makes a set
with room for up to 1,024 entries, and adds an entry for each handle that it wants to watch, with the
conditions and a key of its own. `wait_set_wait` returns up to 64 events, each with the key, the entry
number, and the conditions that hold now. An entry is reported by every wait while a condition holds,
or once until the program arms it again. Channels, processes, threads, and the network device can be
in a set. A set stays in its process.

A change of an object walks through the entries that watch it, 4 at most for each process, and puts them
on the ready lists of their sets. A wait looks only at the ready list, so its cost does not grow with the set. An
entry goes in the hold that takes its handle out of the table. The `close` of a set takes its entries
out in groups of 64, after those of sets that were closed before it. The reaper finishes that if the
thread has to stop. The crate `wait-set` has
the lists, `objects/wait_set.rs` the object, its limits, and its end, and `syscall/wait_set.rs` the
calls. [Wait sets](adr/0061-atomic-waits-wait-sets-timers-and-clocks.md#wait-sets)

ABI 1.13 adds timers to the sets. A timer is an entry that names a time of the monotonic clock and a
period instead of an object. Its event says how many times it was due since the last one. Each set has a
heap of its timers by deadline, in memory that it takes when it is made. A thread that waits parks
until the first timer at the latest, and then moves the timers that are due to the back of the ready
list itself. So the kernel has no list of all timers, and the timer interrupt does nothing for them.
[Timers](adr/0061-atomic-waits-wait-sets-timers-and-clocks.md#timers)

ABI 1.14 adds `device_start`, `device_stop`, and `device_config_read`. The process that starts a
device is its driver, and only the driver reads the first 256 bytes of its configuration space. A
stop, the last handle, or the end of the driver ends the use. In one hold the registry marks the
device as stopping and turns its bus mastering off. The kernel thread then resets it, reads
configuration space once more as a fence, and frees it. A device that does not confirm this reset is
stuck. Nothing waits for these steps but `device_wait` and `object_wait`. The kernel shell turns bus
mastering off in every assigned device before `reboot`.
[Teardown](adr/0060-device-access-from-user-space.md#teardown)

ABI 1.15 adds `device_memory`. It returns a memory object for whole pages of one memory BAR, which the
driver maps like any other object. The mapping is uncached and never executable, no other process can
have it, and no call takes a pointer into it. `device_start` therefore lets the device answer to its
BARs. When the use ends, the kernel thread takes the mappings away before the reset, at most 512 pages
in each turn. It first lets a change of another thread end. A driver that still uses a register faults.
[Registers](adr/0060-device-access-from-user-space.md#registers)

ABI 1.17 adds `interrupt_create` and `interrupt_wait`. An interrupt object stands for one entry of the
MSI-X table of a device. The handler counts each message and masks the entry at the second one that the
driver has not acknowledged, so a device cannot flood the CPU. `interrupt_wait` acknowledges the messages
that the driver has seen, and returns when there are more. The count is a condition of the wait that the
scheduler checks, so a message between the check and the park is not lost. The vector of an entry
comes back after the reset of the device, once the CPU has no message of it left to take.
[Interrupts](adr/0060-device-access-from-user-space.md#interrupts)

ABI 1.18 adds `device_pin`. The driver names whole pages of a memory object, and gets one address for
each page to write into its device. The registry entry of the device then holds a reference to the
object. So the frames stay in place when the driver unmaps them, closes the handle, or ends. The kernel
thread drops the references after a confirmed reset and its fence, one in each hold. A stuck device keeps
its pins, and the next reset that is confirmed releases them. No call releases a pin earlier.
[Memory for the device](adr/0060-device-access-from-user-space.md#memory-for-the-device)

ABI 1.19 puts devices and their interrupts in wait sets. So the thread of a driver can wait for its
clients, its timers, its device, and the interrupts of the device with one call. A handler takes no kernel lock and
cannot touch a set. It sets one bit for its source, after the count, and a thread that waits on a set
looks at the bits of the sources in it, as it does at the clock. The next round moves the
entries behind these bits to the ready list and then checks the counts. An event acknowledges nothing.
`interrupt_wait` with the deadline 0 does that. `arch/x86_64/interrupt_signals.rs` has the bits, and
`objects/interrupt_entries.rs` brings them to the entries.
[Interrupts in sets](adr/0061-atomic-waits-wait-sets-timers-and-clocks.md#interrupts)

ABI 1.20 adds `process_create`, `process_end`, and `process_exit_info`.
A creator gets separate handles to a stopped process and its address space.
ABI 1.21 adds `process_install` and lets native channels carry a process
that has started and an address space with `TRANSFER`.
ABI 1.22 adds fault ports for native threads and processes.
ABI 1.24 adds foreign processes on x86-64: `process_create` accepts a fault
port from an authorized caller, `thread_create` accepts a running foreign
process, `thread_start` accepts pointer 0 for a foreign thread, `int 0x80`
delivers system call reports instead of native calls, and `fault_answer`
accepts action 3 to end a foreign thread.
ABI 1.25 adds `fault_memory_read` and `fault_memory_write` for a live ticket
from the foreign thread's port. ABI 1.26 adds `fault_stop` to request
a new report independent of guest system calls.
The first `thread_start` moves the process to running. `process_end` requests
an end, and `process_exit_info` reads the report after settlement.
[Delegated process control](adr/0063-delegated-process-control.md)

ABI 1.23 adds `device_ports` and `port_read`. On x86-64, a running PCI driver
can open up to eight I/O BARs. The CPU checks access through its TSS bitmap.
A switch closes the CPU's port bitmap. The return to user mode restores ranges
from the scheduler's copy. Grants and withdrawals confirm with any CPU that
can use the driver's root. The call that closes the last device handle waits
for those confirmations. Device reset waits for withdrawal as well.
A mediated serial input grant lets one process
own the receiver through an interrupt handle and read bytes with `port_read`.
One IRQ-safe receiver lock serializes COM1 input, transmit status reads, and
publication to the console ring. The kernel keeps output and takes input back
when that interrupt closes. The serial grant is available in test images only.
[Direct and mediated ports](adr/0060-device-access-from-user-space.md#ports)

One test program, `disk-driver`, is a whole driver outside the kernel. It uses the library `virtio-blk` as
the kernel does, waits for its interrupt instead of polling, and serves one client over a channel and
32 KiB of shared memory. [The first driver](adr/0060-device-access-from-user-space.md#the-first-driver)
has its design and what a request costs. `/disk` stays with the driver of the kernel.

`device_start` also turns MSI-X and bus mastering on, and the end of the use turns both off in its first
hold. **Without an IOMMU, a driver can then make its device read and write all memory**, that of the kernel
included, and raise any interrupt. The kernel trusts it with the whole machine and says so in the boot
log. The pins protect the next owner of the memory from a request that is under way, and from nothing that
the driver does with another address. [Trust](adr/0060-device-access-from-user-space.md#trust-without-an-iommu)

`wait_any` watches up to eight read handles on channels or the network device. It takes
ticks from now. The kernel keeps it for programs of version 1.0, and the runtime does not offer it.
[Handles and messages](adr/0046-handles-and-messages.md)

`protocols/kernel-abi` defines the raw ABI. `runtime/native` wraps it for
Rust programs. `protocols/network` and `protocols/word-count` define the
network and counting service protocols. The kernel gives each service the
only reader of its connect channel. Programs get a writer. They move the
service end of their own channel in HELLO and use `channel_call` for
requests. The protocols share allocation-free encoders and
decoders from `protocols/wire`. The network protocol is 2.0. File-only
counting clients propose 2.0. A counting client that proposes 2.1 can
send a read-only grant of up to 1 MiB of shared memory in a single request.
Each service waits with its own wait set, which reports ready clients in turn.
See [ADR 0043](adr/0043-service-message-format.md).
Shared ABI and protocol types have an explicit representation where callers
consume their layouts. They stay independent of private kernel structures.
User-space services talk over channel protocols and cannot link to privileged
kernel internals.

## Boot and service lifecycle

1. UEFI starts the bootloader, which maps the kernel, boot information, and
   ramdisk. The x86-64 adapter passes the common boot sequence a read-only
   memory map view, the physical-memory offset, the archive, and optional ACPI
   root and framebuffer addresses. The common sequence initializes the display
   for boot and panic output, then COM1, the takeover IDT, memory, the RAM
   filesystem, the object arena, the kernel stack pool, and the scheduler.
   The memory map distinguishes firmware RAM from device memory. The mapping
   code uses the framebuffer's physical range to keep MMIO pages disjoint.
2. The kernel installs validated archive programs into `/bin`. It copies
   ACPI tables from firmware RAM, masks the legacy PIC, drains inherited
   interrupts, and loads the final IDT. The I/O APIC routes COM1. The local
   APIC timer starts after calibration against the ACPI power-management timer
   or PIT channel 2. The kernel then records every PCI function in the device
   registry, with its owner, its settings, and the lengths of its BARs. It binds
   available VirtIO devices, reads CMOS, probes for RDRAND, and attempts the
   FAT32 mount at `/disk`.
3. In normal images, the kernel shell starts `wcd` and starts `netd` if a
   network device handle is available. It retains one connect endpoint for
   each service. Programs launched by the shell receive the console and base
   directory in slots 0 and 1. The shell grants the service endpoints in
   slots 2 and 3 when available. The grants are positional, so slot 3 requires
   slot 2. The user shell passes those grants to its children.
4. A client makes its own channel pair and transfers one end over a connect
   endpoint. The kernel shell polls service exits, reports them, and closes
   the service and connect handles. When a service's endpoint is destroyed,
   its peers see `PeerClosed`. A `channel_call` that is already queued ends
   with `OutcomeUnknown`. The shell does not restart services. Test
   images start no services unless the case asks for one.

## Source layout

The Cargo workspace groups source by component. The tables show the allowed
areas, including directories that only appear when they gain code.

| Area | Allowed directories |
| --- | --- |
| `kernel/` | `src/`, `handle-table/`, `job-accounting/`, `object-arena/`, `wait-set/`, `cpu-state/`, `mapping-table/`, `message-queue/`, `fault-port/`, `cmos-rtc/`, `acpi-tables/`, `boot-handoff/`, `loader/` with `loader/core/` |
| `system/` | `supervisor/`, `process/`, `filesystem/`, `networking/`, `identity/`, `device-manager/`, `logging/`, `shell/`, `utilities/`, `linux/` for the Linux service |
| `drivers/` | `storage/`, `network/`, `usb/`, `display/`, `virtio/` |
| `runtime/` | `native/`, `targets/` for the target files of programs, `libc/`, `posix/` |
| `sdk/` | `c/`, `rust/`, `cpp/` |
| `protocols/` | `kernel-abi/`, `filesystem/`, `device/`, `process/`, `network/`, `wire/`, `word-count/` |
| `tools/` | `boot-image/`, `mkinitramfs/`, `mkdatadisk/`, `mkext4/`, `mkfatdisk/`, `netpeer/`, `package-manager/`, `debugger/` |
| `tests/` | `kernel/`, `services/`, `compatibility/`, `integration/` |

`kernel/Cargo.toml` and `tools/*.sh` sit directly in their areas. Repository
configuration, CI, and documentation live in `.atlas/`, `.cargo/`, `.github/`,
`docs/`, and the named top-level files in `tools/check-layout.sh`.

| Kernel subsystem | Responsibility |
| --- | --- |
| `arch/` | Target-selected interface and machine operations. The check allows `x86_64/` and `aarch64/`. The `aarch64/` adapter implements entry, emergency serial, exceptions, halt, and QEMU test exit. |
| `boot/` | Axiom boot data and common initialization order. The target adapter owns the loader configuration. |
| `memory/` | Frames, the pages of memory objects, paging policy, and heap. |
| `scheduler/` | Thread scheduling, the switch and its last step, the data of each CPU, idle CPUs and the waits of the kernel thread, the save areas for vector state, timer ticks, and cooperative tasks. |
| `objects/` | Object arena, handles, object lifetime, fault ports, and address spaces with their mappings. |
| `capabilities/` | Rights and delegation policy beyond handle tables. |
| `ipc/` | Channels, events, and shared-memory grants. |
| `interrupts/` | Architecture-neutral interrupt routing. |
| `synchronization/` | The kernel's lock type, the lock order, and its checker for debug builds. Built for x86-64 only, until ARM64 has user mode. |
| `syscall/` | Syscall dispatch and user-memory validation. |
| `process/` | Processes, program loading, and boot services. |
| `console/` | Serial console, the input with its one consumer at a time, recovery shell, and ownership of the boot and panic display. |
| `filesystem/` | Glue for the RAM root, FAT32 mount, and disk sync. |
| `devices/` | The registry of PCI functions and their owners, function-level resets, MMIO, DMA, message interrupt setup, driver binding, wall clock, and entropy. |
| `tests/` | Feature-gated QEMU tests. |

- Use `kernel/src/<subsystem>/mod.rs` for kernel subsystems. Only `main.rs`
  sits directly under `kernel/src/`. Keep kernel assembly and architecture
  crate imports under `kernel/src/arch/` behind narrow interfaces.
  [Development rule 8](DEVELOPMENT.md#non-negotiable-rules) covers this boundary.
  The check permits the crate-root target conditions that select the
  common modules, their allocator feature and test lint, and the emergency panic
  writer for each target. The ARM64 memory work removes the module gates.
- Keep reusable components in their owning areas even when the kernel links
  them. `system/filesystem/` owns `vfs`, `fat32`, and `ext4`. The ext4
  library inspects and mounts ext4 volumes through a read-only device trait,
  and mounts them for writing through a second trait with writes and flushes.
  Its private `journal/` module identifies pending work, scans committed
  transactions and checks the resulting block images through an overlay. It
  also encodes the records that Axiom adds. The `writer` module owns
  the device while a volume is writable: changed blocks, the log, the flags in
  the superblock, free and freed blocks, file data, names and the scans before
  they change, files that wait to be removed or shortened, and recovery. The
  crate exports `Opening` and `WritableVolume` from it, with their requests and
  errors. Its crash tests in `writer/tests/` have their own parser, journal
  reader, and model. `tests/write_fuzz.rs` changes damaged volumes through the
  exported calls, on a device that checks each write.
  `tools/mkext4/` generates ext4 test images on the host.
  `system/process/` owns `elf-check`, `initramfs`, and `process-builder`.
  `elf-check` validates native images and has a separate policy for static
  Linux executables and self-relocating static PIEs. The process builder uses
  the native runtime to materialize checked segments in a stopped native or
  foreign address space. Kernel starts use the kernel loader.
  `system/linux/core` owns host-tested `no_std` models for the Linux
  compatibility service: single-thread guest lifecycle and stop-hold
  arbitration, the guest virtual-memory ledger and native effect planner,
  the initial stack and auxiliary vector planner,
  the `FileProvider` boundary and read-only in-memory tree, open-file
  descriptions and descriptor tables, the bounded guest-memory copy trait,
  x86-64 wire records (`stat`, `linux_dirent64`, `iovec`), and x86-64
  system-call decoding and dispatch.
  `tests/compatibility/linux/recipe` owns the host-tested `no_std` parser for
  version-1 fixture recipes used by the compatibility replay and QEMU cases.
  `system/linux/server` applies the models through native process and
  address-space handles. The control thread owns the guest process handle,
  handoff, end and settlement. Its worker owns the address-space handle and
  uses the fault port, guest-memory copies and VM effects. Both threads apply
  decisions under one lifecycle lock and execute native operations outside it.
  The control thread retains the receiver until the worker joins, issues stops
  and sends each caller its reply. Ordinary calls stay in the worker.
  `tests/kernel/linux-launcher`
  applies the start plan using the fixture executable and recipe.
  `tests/kernel/linux-server` owns the shared fixture code and test server
  entry points. The launcher and service binaries are packed only in the
  `linux-probe`, `linux-applets`, `linux-startup`, `linux-io`, `linux-stop` and `linux-batch`
  test images.
  `system/device-manager/pci` owns PCI enumeration, the measurement of BARs,
  the validation and programming of message capabilities, the steps of a
  confirmed reset, and the checks before a function, its registers, or its
  ports are given out
  ([ADR 0060](adr/0060-device-access-from-user-space.md)). It also finds the registers of a VirtIO
  device, and needs only the right to read configuration space for that. The x86-64 adapter binds and counts
  message vectors. `drivers/` owns the VirtIO libraries, which the kernel and programs share, and
  `drivers/display/boot-text` owns the host-tested renderer. The x86-64 adapter
  owns the framebuffer mapping and volatile writes.
  `tools/debugger` owns the host decoder and uses the renderer's font. Kernel
  glue sits in
  `kernel/src/`.
- `tests/kernel/` owns the programs that only test cases pack. `disk-driver/` and
  `disk-client/` speak the private protocol in `disk-protocol/`, which has host tests.
  `performance/` owns the native ring-3 probe. It shares timestamping,
  payloads, sample recording, private-word and memory workloads, the
  mixed-load protocol, and the faulting store with the freestanding Linux
  probe. The native probe handles its store through a same-process fault
  port. The existing Linux
  launcher and service run the same freestanding ELF for forwarded
  `getuid` on Axiom.
- `tests/compatibility/linux/` owns the Linux reference runner, fixture recipes,
  BusyBox pins, frame comparator, and original probes. The recipes and
  frames provide the Linux reference for the Axiom applet and probe cases.
  `alpine.py` provisions the pinned kernel used by the reference and
  performance runners. `tests/integration/performance/` owns the paired
  performance runner, serial parser, statistics, and saved-run replay.
- `kernel/acpi-tables/` validates copies of ACPI tables and resolves table
  selection and ISA overrides. Its host tests use captured firmware bytes.
  The x86-64 boot path uses it to read the interrupt and timer tables.
- Keep package names stable when moving directories. User program directories
  carry the program name and their packages keep the `user-<name>` prefix.
  A program can contain its own host-tested library, as in
  `system/utilities/edit/core`.
- Create an allowed directory when it gains code. For a new area, second-level
  directory, or kernel subsystem, update this section and `tools/check-layout.sh`
  together as an architectural change. Place crates in their component area
  and make each one a workspace member. The workspace has no catch-all
  `crates/` area.
- `tools/check-layout.sh` checks tracked and unignored files, allowed paths,
  workspace membership, and license declarations. It enforces kernel assembly
  and architecture symbol placement with the documented exceptions. It also
  rejects `forced-target` assignments. It runs first in `tools/ci.sh checks`.
