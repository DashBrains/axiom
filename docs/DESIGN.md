# Axiom design

> This document describes the system Axiom is designed to become. It does not
> describe the current implementation. [ARCHITECTURE.md](ARCHITECTURE.md)
> describes the system as built, and [roadmap.md](roadmap.md) describes the way
> from one to the other.

Axiom is an operating system designed from scratch. It takes some of Windows
NT's architectural ideas, some of BSD's integrated-system philosophy, and some
concepts from modern microkernels.

The goal is not a radically experimental OS that nobody can program for. The
goal is a system that is architecturally coherent, practical, extensible,
high-performance, and usable every day. You install it, update it, browse the
web, develop software, play games, and run servers on it.

One significant design choice comes first, and most of the remaining design
follows from it:

**Axiom is object-based and capability-oriented, with a relatively small
kernel, isolated system services, and a stable native API.**

This is the overall design. Details that need more room, or that are not
decided yet, belong in [architecture decision records](adr/README.md) (ADRs).
Where this document says that something is open, an ADR settles it before the
code that depends on it is written. Code samples show the intended shape. They
are not definitions.

---

## Terms

These terms have one meaning throughout Axiom's documents.

| Term | Meaning |
|---|---|
| **kernel** | The only privileged part of Axiom (ring 0 on x86-64, EL1 on ARM64): scheduling, memory, objects and handles, IPC, interrupts. It provides mechanisms, not operating-system services. |
| **microkernel architecture** | The design style: a small kernel, with operating-system functionality in isolated user-space components. Individual components are named by their role (driver, service), never "a microkernel". |
| **core services** | The six services every Axiom system runs: the supervisor (the first process, which starts the others), the process loader, the device manager, the namespace (VFS) service, the event log, and the audit service. |
| **selected components** | Everything else a given system chooses, whether Axiom's own or a third party's: drivers, filesystems, network, display, input, audio, identity and sessions, packages and updates, time, portals, and the Linux service. |
| **Axiom Base** | The kernel, the core services, and the selected components, built into a bootable system that brings up its devices, mounts a root filesystem, and starts one program. It is what someone takes to build their own system: Axiom's equivalent of "the Linux kernel". |
| **userland** | Everything above the base: shells, the C library, utilities, the desktop, and applications, whether native or a foreign userland running on a compatibility service. |
| **editions** | The configurations the Axiom project builds and releases: **Axiom Base**; **Axiom Server**, an installable system with a console userland; **Axiom Desktop**, an installable system with a graphical userland. |
| **Linux environment** | One isolated Linux userland with its own files, processes and users, run by its own instance of the Linux service. |

---

## 1. High-level architecture

The complete picture, simplified:

```text
+-------------------------------------------------------+
|                    APPLICATIONS                       |
|                                                       |
|   Native Apps       Linux Apps       Managed Apps     |
|   (Rust/C/C++)      (Alpine)         (Java/.NET/etc.) |
+-------------------------------------------------------+
|                 USER-SPACE RUNTIMES                   |
|                                                       |
|   Native SDK        Alpine/musl      Language         |
|   and C library     userland         Runtimes         |
+-------------------------------------------------------+
|                 SELECTED COMPONENTS                   |
|                                                       |
|   Drivers      Filesystems   Network     Display      |
|   Input        Audio         Identity    Updates      |
|   Time         Portals       Linux Service            |
+-------------------------------------------------------+
|                    CORE SERVICES                      |
|                                                       |
|   Supervisor      Process Loader    Device Manager    |
|   Namespace       Event Log         Audit             |
+-------------------------------------------------------+
|                  NATIVE SYSTEM API                    |
|                                                       |
|     Objects  |  Handles  |  IPC  |  Capabilities      |
+-------------------------------------------------------+
|                        KERNEL                         |
|                                                       |
|     Scheduler         Virtual Memory                  |
|     IPC               Object/Capability Management    |
|     Interrupts        Low-level Synchronization       |
+-------------------------------------------------------+
|                HARDWARE / PLATFORM                    |
|                                                       |
|              x86-64  /  ARM64  /  Devices             |
+-------------------------------------------------------+
```

These are *conceptual layers*. Applications do not necessarily communicate
with every layer in sequence.

An application might invoke a native kernel operation directly, while a
filesystem request goes through a user-space service. The design also calls
for fast paths that avoid unnecessary message passing.

The architecture has three important boundaries:

1. The **kernel boundary**. Only essential mechanisms run with unrestricted
   kernel privileges.
2. The **service boundary**. Higher-level OS functionality runs in separately
   managed system processes.
3. The **interface boundary**. Applications use stable APIs rather than
   depending on internal kernel implementation details.

The third boundary is particularly important. It allows the scheduler, the
filesystem implementation, the networking stack, or a storage driver to change
without forcing applications to be rewritten.

### Two equal architectures

Axiom targets 64-bit x86-64 desktop processors and 64-bit ARM64 machines, from
desktops to Raspberry Pi-class boards. It does not target 32-bit processors or
Apple Macs.

ARM64 is an equal target, not a later port. The kernel has one architecture
interface, and each architecture implements it in its own directory. The
objects, rights, errors and service protocols are the same on both. What
differs stays behind that interface, such as the entry convention, the
register state, the fault details, cache maintenance and the page sizes.
Programs ask for the page size and never assume it.

The x86-64 kernel implements this boundary today. Its boot adapter supplies
Axiom boot data to shared initialization. Common code owns policy, including
which address space runs, when its frames can be reclaimed, and how a syscall
validates its arguments. The architecture supplies the corresponding machine
operations. [Kernel architecture interface](adr/0047-kernel-architecture-interface.md)

On x86-64 the kernel saves the x87, SSE, and SSE2 registers when a user thread
leaves the CPU and has not stopped, and loads them when one comes. It does not
use them itself. It never waits for the first use, because a program could then
find out that another one used them. AVX needs a larger save area and stays off. The
programs of the image use SSE and SSE2. Their target is Axiom's own, because the
kernel's target has no vector registers, and a Linux target would make libraries issue
Linux calls. Their cryptography stays portable code that does not depend on the CPU. Each
thread also has a thread pointer of its own, which programs use for thread-local data.
ARM64 gets the same rules with its user mode.

The x86-64 interrupt path takes its routing from copied ACPI tables.
It masks the legacy interrupt controllers and uses the local APIC timer
and the I/O APIC serial route. The kernel can bind a PCI endpoint to a single
MSI or MSI-X message, whose vector stays reserved until reboot. The APIC test
uses both modes. An assigned device can have up to 8 MSI-X messages, and their
vectors are used again after its reset. The block and network drivers of the
kernel poll for completions. The disk driver of a test case is a program and sleeps until its
interrupt.

The boot CPU and secondaries use the same defined control-register settings. Secondary
CPUs validate their local APIC version before configuring it. On reboot the kernel holds
the disk turn through reset and reads the published device state to shut down DMA without
taking the PCI lock. See [ADR 0062](adr/0062-several-cpus.md).

[x86-64 interrupt design](adr/0055-x86-64-interrupts-and-acpi.md)

The first ARM64 kernel uses its own UEFI loader, an interim EL1 handoff, and
architecture-local entry, serial, and exception code on QEMU. Shared
initialization begins once the ARM64 adapter supplies the memory map and
mappings. ADR 0054 defines this transition.

New work usually runs on x86-64 first. A release claims an architecture only
for what was tested on it, and a claim about a physical machine needs a test on
that machine.

---

## 2. What belongs inside the kernel

One of the first decisions when designing an OS is determining what qualifies
as a kernel responsibility.

Axiom uses the following criterion:

A mechanism belongs in the kernel if implementing it outside the kernel would
require duplicating privileged authority, compromise a fundamental isolation
guarantee, or introduce unacceptable costs on an essential execution path.

That suggests a kernel considerably smaller than Linux, but not necessarily as
minimal as an academic microkernel.

```text
AXIOM KERNEL
|
+-- Architecture Layer
|   +-- CPU initialization
|   +-- Interrupt handling
|   +-- Context switching
|   +-- Architecture-specific instructions
|
+-- Execution
|   +-- Threads and scheduler
|   +-- CPU affinity
|   +-- Scheduling classes
|   +-- Fault delivery to user space
|
+-- Memory
|   +-- Address spaces and page tables
|   +-- Physical memory allocation
|   +-- Memory objects and mappings
|
+-- Objects
|   +-- Object types and lifetime
|   +-- Handle tables
|   +-- Capability validation
|   +-- Revocation domains
|   +-- Jobs and quotas
|
+-- IPC
|   +-- Channels and message passing
|   +-- Shared memory
|   +-- Notifications
|
+-- Devices
|   +-- Device assignment
|   +-- Interrupt objects
|   +-- DMA control through an IOMMU
|
+-- Synchronization
    +-- Wait queues
    +-- Atomic waits
    +-- Timers
```

Note what is missing: no TCP/IP stack, no filesystem, no program loader beyond
the small one that starts the supervisor, no shell, no window manager, and no
knowledge of Linux system calls.

Those live outside the kernel.

This matters because an error in a network driver should not automatically
have the same consequences as an error in the memory manager.

### Kernel vs system service

The following table makes the distinction concrete.

| Component | Location | Reason |
|---|---|---|
| CPU scheduler | Kernel | Must control CPU execution |
| Virtual memory | Kernel | Requires privileged page-table control |
| IPC | Kernel | Establishes protected communication |
| Filesystems and namespace | User space | Can operate using delegated storage and memory authority |
| Networking | User space | Can be independently developed and restarted |
| Device drivers | User space | Better fault isolation |
| Program loading | User space | Parses untrusted files |
| Identity management | User space | Policy separate from kernel enforcement |
| Linux compatibility | User space | One optional interface among others |
| GUI/window manager | User space | Not fundamental to kernel operation |

Exceptions could be made for carefully defined, performance-critical paths, each
recorded in an ADR. The objective is principled separation, not isolation at any
cost.

---

## 3. The most important abstraction: everything is a typed resource

Here Axiom takes inspiration from Windows NT.

Rather than letting each subsystem independently invent its own
resource-management conventions, Axiom defines a common object model.

Examples:

```text
Kernel Object
|
+-- Process
+-- Thread
+-- AddressSpace
+-- MemoryObject
+-- Channel
+-- Event
+-- Timer
+-- Interrupt
+-- Device
+-- Job
+-- RevocationDomain
```

Not everything has to be an actual kernel object. A file, a network socket or
a window is a service-owned resource exposed through a typed,
capability-bearing handle.

That distinction preserves a consistent programming model without moving all
implementations into the privileged kernel.

### What an object looks like

A simplified, Rust-like definition:

```rust
struct ObjectHeader {
    id: ObjectId,
    object_type: ObjectType,
    generation: u64,
    ref_count: AtomicUsize,
}

struct KernelObject {
    header: ObjectHeader,
    implementation: ObjectData,
}
```

The object has a type, an identity, a lifetime, and an implementation.

For memory safety, callers do not receive an unrestricted pointer to the
object.

Instead, they receive a **handle**.

```rust
struct Handle<T> {
    slot: u32,
    generation: u32,
    _type: PhantomData<T>,
}
```

The handle is an opaque reference resolved through the process's handle table.
Each process has exactly one table, and the kernel protects it.

The generation field detects stale references when slots are reused.

A handle's declared type gives native APIs compile-time checking. The kernel
must still validate the underlying object type and associated rights at
runtime, because user-space code and syscall arguments cannot be trusted.

### Why typed handles matter

Consider a process requesting access to a memory object.

Instead of passing an arbitrary integer and relying on conventions:

```rust
let memory: Handle<MemoryObject> = ...;

memory.map(
    address_space,
    Permissions::READ
)?;
```

An API can explicitly distinguish a memory handle from a thread handle.

This gives a consistent resource-management approach throughout the operating
system.

---

## 4. Handles and capabilities: separating identity from authority

Axiom takes the NT handle model a step further by designing explicit
capabilities into the system from the start.

An object answers:

*What resource is this?*

A capability answers:

*What authority does the holder have over it?*

For example:

```text
Object: File #582

Capability A:
    Read
    Inspect metadata

Capability B:
    Read
    Write
    Inspect metadata

Capability C:
    Read
    Write
    Delete
    Delegate access
```

Two processes can hold handles referring to the same underlying resource while
possessing different rights.

Conceptually:

```rust
struct Capability {
    object: ObjectRef,
    rights: Rights,
    guards: RevocationGuards,
}
```

The capability metadata is maintained in protected kernel or service-managed
tables, not supplied as an editable user-space structure.

Rights are specific to the kind of object. The kernel checks rights on kernel
objects. A service checks rights on the resources it owns, so permission to
send a message to a filesystem is not permission to write a file.

Capabilities can also be delegated with reduced permissions:

```rust
let read_only = file.restrict(
    Rights::READ
)?;

child.grant(read_only)?;
```

The child receives less authority than the parent.

It cannot manufacture additional permissions simply by modifying its handle
value.

### Where authority comes from

All authority starts in one place. At boot, the kernel hands the supervisor
the root resources. The supervisor gives each service only what the system
manifest names, and each program passes on only what it holds.

A few operations need no handle, because they touch nobody else's state.
Reading the clocks, including wall-clock time, and drawing random numbers are
the main ones. The full list is short, closed, and written in
[ADR 0044](adr/0044-kernel-abi-version-and-entry-library.md). Nothing else is ambient, so the handles
a process holds answer the question "what is this program allowed to do?"

### Revocation

Revocation is not automatically easy in capability systems. Axiom makes it
part of the kernel, through **revocation domains**.

- A handle can be bound to a domain when it is derived. The kernel checks the
  domain on every use of the handle.
- Domains form a hierarchy. Revoking a domain also revokes every domain below
  it.
- A holder can delegate a revocable handle with the same guards or with more,
  and never with fewer, so passing a handle on never escapes revocation. To
  take back one copy later, the holder adds a domain of its own first.
- A handle carries a small, fixed set of guards. One can follow the life of a
  service and another the life of a login session.
- A revoked domain never comes back to life.

Revoking stops new use at once. Queued handles arrive dead, and mappings made
through revoked handles are removed. Work already in progress is a separate
question, so there is a second, explicit signal called **quiesced**. It means
that no CPU and no device still acts on the old grant. The kernel cannot know
whether a service has finished, so each service confirms that itself. A driver
restart waits for the kernel, and logout waits for both. A closed connection
alone never implies either.

A service-owned resource is reached through a channel, so the same mechanism
covers files, sockets and windows. Whatever a program receives through a
guarded connection gets its guards. Memory that a client only lends to a
service is the exception. Revocation does not erase data that was
already copied, and it does not undo work that was already done.

The races between revoking and using a handle are specified in an ADR, which is
reviewed before the kernel ABI is frozen.

This gives the system one consistent authority model.

---

## 5. The native kernel interface

This section describes how applications interact with the kernel.

Axiom distinguishes three things:

- The raw kernel ABI.
- The native system library.
- Higher-level system APIs and language runtimes.

They should not be the same thing.

```text
Application
    |
    v
libaxiom (native system library)
    |
    +---- Ordinary library functionality
    |
    +---- Client stubs for system services
    |
    +---- libaxiom-kernel (supplied by the kernel)
                 |
                 v
             Kernel ABI
```

Native programs enter the kernel through `libaxiom-kernel`, a small library
that the kernel supplies and maps into each program. Its versioned
symbols are the stable contract. System call numbers stay behind it, so they
can differ between architectures.
[ADR 0044](adr/0044-kernel-abi-version-and-entry-library.md) defines the library
and the ABI version that each program records.

The kernel ABI is relatively small.

For illustration:

```rust
enum KernelOperation {
    HandleClose,
    HandleDuplicate,
    HandleRestrict,
    DomainRevoke,

    ChannelCreate,
    ChannelSend,
    ChannelReceive,

    MemoryCreate,
    MemoryMap,
    MemoryUnmap,
    MemoryProtect,

    ThreadCreate,
    ThreadStart,
    ThreadExit,
    ThreadWait,

    Wait,
    Signal,
}
```

This is a conceptual API, not a complete syscall definition.

The kernel ABI does not include something like `http_get()` as a primitive
kernel syscall, and not even `file_open()`.

Those operations are higher-level services.

A native application might use:

```rust
let file = axiom::fs::open(
    "/home/alice/report.txt",
    OpenOptions::read_only()
)?;
```

`libaxiom` resolves that path from a directory handle the program was given. It
sends a request to the namespace service, and the filesystem service performs
the operation using its own storage authority.

The application does not need to know how that interaction works.

This provides an important separation:

**The native programming interface can remain stable even when the internal
implementation of an OS service changes.**

### ABI vs API

Axiom maintains four distinct compatibility promises.

| Contract | Purpose |
|---|---|
| Kernel ABI | Stable low-level interaction with the kernel |
| Native API | Stable application-facing programming interface |
| Service protocol | Versioned communication between system components |
| Driver interface | Controlled interface for hardware-facing modules |

These contracts are versioned independently.

A small, stable kernel ABI is easier to preserve than a huge one exposing
every internal subsystem.

The prototype's kernel ABI is replaced once before 1.0, without compatibility
shims. By then the new interface has run Axiom's services and real Linux
programs on both architectures. From that point it is frozen, and later changes
only add to it.

---

## 6. How components communicate: IPC

This is where the microkernel influence becomes obvious.

IPC means *inter-process communication*.

With filesystems, networking, and drivers outside the kernel, those services
must be able to communicate efficiently.

Axiom uses typed, bidirectional channels.

```text
+-------------+        IPC         +---------------+
| Application | <----------------> | File Service  |
+-------------+                    +---------------+
                                           |
                                           | IPC
                                           v
                                   +---------------+
                                   | Block Driver  |
                                   +---------------+
                                           |
                                           v
                                        Storage
```

The kernel provides the underlying communication mechanism.

The services define what messages mean.

For example:

```rust
enum FileRequest {
    Open {
        directory: Handle<Directory>,
        name: String,
        options: OpenOptions,
    },

    Read {
        file: Handle<File>,
        offset: u64,
        length: u64,
    },

    Write {
        file: Handle<File>,
        offset: u64,
        buffer: SharedMemory,
    },

    Close {
        file: Handle<File>,
    },
}
```

Each message has one Rust definition. [ADR 0043](adr/0043-service-message-format.md)
defines derived encoders and strict decoders for native channel services.
The client and service agree on a protocol and version once when they
connect. Operation outcomes distinguish failures without an effect from
failures that require the caller to check what happened. Each protocol
states what a client sees when a request is cancelled, refused, or cut
off by a restart. A second language can motivate an interface
description later.

A service cannot automatically access every object belonging to its client.
The kernel mediates the transfer of explicitly delegated handles and
capabilities. It also tells the receiver who sent a message. That label names
only the direct sender, and it grants nothing.

The old channel operations copy granted handles. A copy into another
process, in a message or at spawn, requires `DUPLICATE` and `TRANSFER`.
A queued memory handle keeps its frames alive until receipt or queue
destruction. The receiver can map them with a lower maximum permission.
The counting service reads a shared memory grant of up to 1 MiB while
the channel carries only the length, handle, and reply.

ABI 1.5 adds channels with one reader per end, move and copy transfers,
and limits of up to 8,192 bytes and eight handles. A move requires
`TRANSFER`. Only a move can pass on the receiving right. Losing that right
discards queued messages destined for the end. Detached queues keep their
payer and any teardown completion dependency while their references drain.
The kernel records the
sender's process label in each message and reports the kind and rights of
the received handles.

`object_wait` waits for conditions of one object until a deadline: a message,
room, or the loss of a new channel's reader, and the end of a process, of a
thread, or of the reset of a device. It returns the watched conditions that
hold. They are hints, so a later send can still find the queue full.

A wait set waits for many objects at once, so a service can wait for room on
one channel and for messages on others. A program adds an entry for each handle
with the conditions and a key, and each wait returns up to 64 events. An event
is reported for as long as its condition holds, or once until the program arms
the entry again, which threads that share a set need. The cost of a wait does
not grow with the number of entries. An entry goes with its handle.
[Wait sets](adr/0061-atomic-waits-wait-sets-timers-and-clocks.md#wait-sets)

An entry can also be a timer, so a service waits for its clients and for its own
times with one call. A timer is due once or at a fixed interval. A service that
was late gets one event with the number of times it missed, and the interval
does not shift. Timers and channels take turns, so neither can hold up the other.
[Timers](adr/0061-atomic-waits-wait-sets-timers-and-clocks.md#timers)

A driver adds its device and the interrupts of the device to the same set as its clients. An event of an
interrupt has the count of its messages and comes again until the driver has acknowledged that count.
Once the use of the device has ended, the event has the count 0. A device has an event when its reset is over
and the memory that it had pinned has been given back. One that does not confirm its reset is stuck. It has
an event too, and keeps that memory.
[Interrupts](adr/0061-atomic-waits-wait-sets-timers-and-clocks.md#interrupts)

ABI 1.6 adds `channel_call` for request and reply protocols. The kernel
admits the request payload, call table and reply backing as one batch
before it queues the request. The destination channel pays for the
request payload. The caller endpoint's job pays for the ID table.
The calling thread's job pays for the reserved reply and handle slots.
It assigns a request ID and restores the caller's ID on delivery. The
matching reply can arrive while the caller's ordinary queue is full.
Warm byte-only starts can stage the batch from the mapped heap under the
local owners. A refusal frees the draft before global validation retries.
After the request enters the queue, a failure returns `OutcomeUnknown`.
A deadline that passes never establishes whether the service acted. The counting and
network services use a write-only connect grant for clients, accept the
only reader of each client channel through HELLO, and answer calls with
the request's ID. Network streams still use ordinary messages for
backpressure.
[Handles and messages](adr/0046-handles-and-messages.md)

### Performance compared with Linux

This design is potentially slower than Linux.

If every small operation requires several process context switches and copies
large buffers between processes, performance can suffer.

Axiom therefore provides three communication paths:

1. **Small messages** travel inline through kernel-managed channels. They suit
   open, close, configuration, and control requests.
2. **Shared-memory transfers** grant access to a memory object without copying
   the entire payload. They suit large file transfers, networking, and
   multimedia.
3. **Asynchronous submission rings** submit batches of operations using shared
   queues and completion notifications. They suit high-throughput storage and
   network operations.

The third approach is particularly relevant.

An application should not need a synchronous round trip for every individual
I/O operation.

An API could expose something like:

```rust
let queue = io::Queue::new(256)?;

queue.submit([
    read(file_a, buffer_a),
    read(file_b, buffer_b),
    write(file_c, buffer_c),
])?;

let completions = queue.wait().await?;
```

The implementation can batch requests, reduce transitions, and handle them
asynchronously. A ring is a convention between two programs over shared memory
and notifications. The kernel does not interpret its contents.

This is not inherently a microkernel invention (modern Linux also employs
sophisticated asynchronous I/O), but it is particularly useful when IPC is a
central architectural mechanism.

---

## 7. Processes, threads, and scheduling

Axiom separates concepts that traditional operating systems sometimes expose
as one tightly coupled unit.

```text
Job (quotas)
|
+-- Process
    |
    +-- Address Space
    |
    +-- Handle Table
    |
    +-- Runtime Context
    |
    +-- Thread 1
    +-- Thread 2
    +-- Thread 3
```

A process is primarily a container of execution resources.

A thread is a schedulable execution context. ABI 1.7 lets a program create threads in
its own process. No thread has a special role: the first one can leave while others
go on, and the process ends when the last one has left. No call ends one thread from
outside, because it could hold a lock that the others need. An unhandled fault in one
thread ends the process for the same reason. The runtime of the programs builds threads that run a
closure on these calls. Join can take the value and free the stack after the thread stops. A
later spawn, join, or handle drop can free the stack of a stopped detached thread if its closure
returned and the worker released its result. The last owner destroys the result in place. In
other cases the range stays until the program ends.
ABI 1.10 lets a thread wait for a word in memory, also in memory that two programs share. The
runtime's mutex, condition variable, and one-time cell wait on private words.
[Threads](adr/0059-threads-thread-local-storage-and-vector-state.md)

An address space is a memory-mapping environment.

A handle table describes which resources the process can access. The
kernel grows each table in slabs paid for by the table's job. Until quota
enforcement, each table can install 1,024 of the 65,536 slots that the
current handle format can name.
Each process has a stable control for its table and admission mark. The process
lock guards the control below the object lock.

A job groups processes that share limits and end together.

### Creating a process

Conceptually:

```rust
let process = ProcessBuilder::new()
    .executable("/system/bin/editor")
    .memory_limit(512.megabytes())
    .grant(filesystem_capability)
    .grant(display_capability)
    .spawn()?;
```

Internally:

```text
Process creation
      |
      v
Create job, address space and handle table
      |
      v
Validate and load executable
      |
      v
Map runtime and libraries
      |
      v
Install the granted handles
      |
      v
Create initial thread
      |
      v
Scheduler starts execution
```

The loader library coordinates these operations. The kernel owns protected
objects and execution primitives. The memory limit becomes a quota on the job.

ABI 1.20 provides `process_create` for a stopped process and an empty address
space. The creator maps memory there, creates the first thread, and starts it.
ABI 1.21 lets the creator move or copy up to eight handles at a time with
`process_install`. The call returns the target's handle values in input order.
The creator can put them in the start record. Native channels can carry a
process after its first start and an address space with `TRANSFER`.
The kernel reads no file for it. A process ends with its last handle by default.
A creator can permit a running process to outlive its handles. `process_end`
requests an end using `ADMIN`, and `process_exit_info` reports the reason after the
reaper frees handles, mappings, and page tables. An address-space handle can
keep the empty object alive, and its operations return `NotFound` after argument
validation. Production launches use `spawn`. The `process-builder` library
validates an ELF image before creating a process, then fills each segment through
a private writable mapping. It removes that mapping before mapping the segment
in the child. At start it checks grant owners, maps the stack and record, and
creates the stopped first thread. It writes the record's roles and arguments
and fills its handle values as each install batch commits. It removes its
writable alias before starting the first thread. The builder
ends a stopped process on failure or drop. Each committed move belongs to the
child, including if a later batch fails. Archived ABI 1.0 images still start
through `spawn`.
[Delegated process control](adr/0063-delegated-process-control.md)

For Linux startup, the same segment materializer consumes a checked image with
its load bias already applied. The launcher owns the stopped foreign process
and ends it if any segment fails to map. The stack planner supplies the entry
stack bytes, their address, and the stack and guard ranges. The launcher must
still map the stack and start the guest.

ABI 1.22 lets a handler bind a fault port to a native thread or process it
controls. A fault stops the thread and the first open binding gets the report.
The receiver can repair the cause and resume the thread, or pass the report
outward. Each delivery gets an opaque ticket from a sequence that reaches
2^54 - 1 before exhausting. The port looks it up using links reserved in the
thread's fault record. Closing the receiver or ending its process invalidates
those tickets. The reaper moves pending and delivered
reports onward, one process per hold. An unhandled fault ends the faulting
process. Native programs have no Unix signals. ABI 1.24 adds foreign processes
on x86-64 with wide address spaces, empty handle tables, start reports,
`int 0x80` and per-CPU `syscall` forwarding (without `swapgs`, returning through
the single `iretq`), and action 3 to end a foreign thread.
ABI 1.25 lets a receiver use a live ticket to read or write up to 8,192 bytes
in the stopped foreign process. An error leaves the destination untouched by
the copy. With ABI 1.26 a receiver can request a fresh report from a live
foreign thread using `fault_stop`. One report satisfies the requests pending
when it is made. The receiver coordinates all callers before answering it.
[Exceptions and foreign execution](adr/0050-exceptions-and-foreign-execution.md)

### Jobs and quotas

The x86-64 kernel observes object and execution records, committed memory
objects, private page tables, range storage, loader buffers, queued
payloads and call backing in one
internal root job. Existing capacity checks still govern admission.
The object arena can add stable slabs of 256 slots up to a temporary cap of
2,048 reserved, live, free, or retired slots. The kernel pays for slab
backing before allocation and transfers the live slot charge to its owner.

[Root job accounting](adr/0067-root-job-accounting.md)

Under the quota design, one program cannot exhaust a small shared table for everyone.
Every page, object, handle and queued byte is charged to a job. Jobs nest, and
a child job cannot exceed its parent.

The kernel reserves the charge before an operation takes effect. A job that
reaches a limit gets a specific error, and its neighbors keep working as long
as their limits fit together into that of the parent. Limits are hard.
Interrupt and context-switch paths never allocate, so they use memory
reserved in advance.

Jobs also carry CPU and memory limits for a whole Linux environment, with a
hook that decides what happens when it runs out of memory.

### Scheduling model

Axiom begins with a small collection of explicit scheduling classes.

| Class | Intended use |
|---|---|
| Fair | Normal applications |
| Latency-sensitive | Interactive applications |
| Real-time | Workloads requiring specified scheduling guarantees |
| Background | Low-priority maintenance |
| Idle | Opportunistic workloads |

The x86-64 kernel starts up to eight CPUs. Each CPU schedules user threads from
one round-robin table and uses its own stacks, page-table root records and local
timer. The boot CPU also runs the kernel executor and advances the clock.
CPU affinity is future work. A CPU
that can use a changed address space confirms that it dropped the old translations
before frames can be reused or new access can be given. A CPU can answer a nudge,
a timer tick, or a ticket-lock wait without taking a lock. NUMA awareness and priority inheritance are goals
without a planned release. Axiom promises no hard real-time guarantee before one is proven.

The kernel starts with one lock around its shared state. That lock is never
held across a blocking path, a page fault, a wait for a pager, or a wait for
another CPU. Measurements decide whether it is split later. Today `OBJECTS` is this
lock. Memory, the heap, the scheduler, the device registry, the network
driver, and the console have small locks of their own, all in one order.
Eligible native messages without handles can use the process, address-space,
and channel pair locks. A global round handles page waits and wait-set notifications.
The kernel lock protects the owners and waiters of file turns. File calls
park for those turns and poll the disk outside the kernel lock. The kernel
thread advances independent teardown and device work while it waits for the
console, disk, or peers. It queues diagnostics for the console owner and keeps
shell writes synchronous. A device reset polls for the replies that guard
withdrawal. [Several CPUs behind one kernel lock](adr/0062-several-cpus.md) describes the design.

One architectural decision is **not to allow arbitrary external code to
replace the privileged scheduler**.

Instead, Axiom offers controlled scheduling policies through a defined
interface. That preserves the kernel's control over execution while allowing
specialized deployments to customize scheduling decisions. A separate
scheduling-policy service might influence choices, but the kernel remains
responsible for the invariants that safe CPU scheduling requires.

---

## 8. Memory-management architecture

Memory management is another area with an object-based design.

Rather than exposing only raw memory allocation, the kernel provides
first-class memory objects.

```text
Physical memory
      |
      v
Physical Page Allocator
      |
      v
Memory Objects
      |
      v
Virtual Address Spaces
      |
      v
Process Memory Mappings
```

A memory object represents a collection of physical or potentially
demand-backed pages.

An address space owns immutable address limits and describes the mappings
visible to a process. A native program gets the 1 GiB window. The larger
x86-64 range begins at `0x10000` and ends one page below 2^46. Foreign
processes and wide test spaces use those bounds. A handle names the target's limits for
mapping and queries. User copies use the limits of the process that owns the
buffer.

The two are separate.

For example:

```rust
let memory = MemoryObject::create(
    64 * MB,
    MemoryFlags::ANONYMOUS
)?;

address_space.map(
    &memory,
    VirtualAddress::ANY,
    Permissions::READ | Permissions::WRITE
)?;
```

Two processes can share the same memory object through separate mappings,
with different access rights. A copy-on-write child of an object shares its
pages until one side writes to them. A mapping is writable or executable, not
both at once. A program may create executable memory only if its launcher
allows it.

A system call that reads or writes user memory takes effect at once or not at
all. It holds no page while it waits for one, so a pager that never answers
cannot delay a revocation. The kernel's system calls follow this rule today.
A program can create anonymous objects, map them in an address space it can write,
change the permissions of its mappings, and share an object with another
program through a message or at spawn. The driver of a device can also map its
registers, as uncached memory that no system call reads or writes. Once a mapping
change begins, it holds a reference to its target address space. A call that finds
a changing range waits at that address space. If the target ends during a change, the reaper frees its remaining
mappings. Copy-on-write is not implemented yet.
[ADR 0045](adr/0045-memory-objects-and-user-copy.md)
defines memory objects, mappings, and these rules. It also says
[in what order a mapping changes](adr/0045-memory-objects-and-user-copy.md#changing-a-mapping),
including confirmation when several CPUs can use it.

### Application allocators

This is an important distinction.

The kernel does not have to manage every individual application allocation.

A typical application's allocator could look like:

```text
malloc() / Rust allocator
     |
     v
User-space memory allocator
     |
     v
Requests larger memory objects
     |
     v
Kernel memory objects
     |
     v
Physical page allocator
```

This lets applications use specialized allocators without requiring them to
modify the kernel.

In other words, a case such as a cloud provider swapping out a memory
allocator could be handled at several layers. Not every allocator
customization requires a kernel fork.

### Paging

The kernel owns page tables, faults, and copy-on-write. Each x86-64 space's
private page tables, including its root, are bounded by grantable frames and
job charge; map and protect count and promise needed tables before marking a
range, and install large counts in bounded holds of at most 32 tables. Shared kernel
tables have no charge against a space. An unmap keeps empty tables until
teardown. Each teardown hold frees at most 32 tables and bounds how many
empty entries can be examined between frees. A removal pass sends one confirmation
after its last changed group. The caller reloads the target root if it still
has it loaded and another CPU changed entries. The kernel waits for replies
with interrupts enabled and releases the mark on the range afterward. User-space pagers
supply the content of file-backed memory, so a filesystem service can serve a
mapped file.

The x86-64 kernel heap acquires shared backing as an explicit step of
allocation. The global allocator only serves capacity that its caller has
already acquired. The kernel prepares release metadata and DMA capacity in
advance so cleanup can run under memory pressure. The current heap keeps
installed extents for reuse within its cap.
[Kernel heap backing](adr/0069-kernel-heap-backing.md)

Under memory pressure, the system drops clean file pages, writes other pages to
a swap volume, and tells jobs that memory is short. Pagers and the services
they depend on stay in memory, so paging cannot wait on itself. The pager
protocol and the eviction policy are open.

---

## 9. How the runtime layer works

The runtime layer gets its own architectural treatment because the OS should
not be coupled permanently to any particular programming language.

There are three major execution environments.

```text
                       Axiom
                          |
       +------------------+------------------+
       |                  |                  |
       v                  v                  v
     Native             Linux             Managed
     Runtime            Service           Runtime
       |                  |                  |
   Rust/C/C++      unmodified Linux     JVM / .NET
       |               binaries              |
       +------------------+------------------+
                          |
                          v
                    Native OS API
```

### Native runtime

For Rust, C, and C++, Axiom ships the system SDK and libraries.

Potential components:

```text
libaxiom
libaxiom-kernel
libaxiom-fs
libaxiom-net
libaxiom-process
libaxiom-memory
libaxiom-async
libaxiom-display
```

These expose the native application-facing interfaces.

### Native C library

Existing source code depends on familiar operations such as `open()`,
`read()`, `mmap()` and `socket()`.

Rather than forcing the native kernel ABI to copy POSIX, a C library provides
them on top of `libaxiom`. It serves Axiom's own userland and programs rebuilt
for Axiom. An ADR decides whether it starts from an existing library.

Some operations translate straightforwardly. Others, particularly `fork()`,
Unix signals, and process credentials, need careful implementation support.

### Linux programs

A POSIX API alone does not guarantee Linux binary compatibility. Unmodified
Linux executables need a compatible syscall ABI, an executable loader, and the
Linux behaviors those programs rely upon.

POSIX compatibility and Linux binary compatibility are separate projects.
Axiom does both, and Linux binaries come first, because they bring an existing
collection of software. Section 14 describes the Linux service.

### Managed runtimes

JVM, .NET, and similar runtimes sit above the same native API, or run as Linux
programs until a native version exists.

Their garbage collectors, language threads, exception systems, and
application-level memory allocators remain outside the kernel.

The OS provides the necessary primitives without embedding language-specific
concepts into its privileged core.

---

## 10. Filesystem and storage architecture

Axiom does not embed a filesystem implementation into the kernel.

Instead, it separates the namespace, the filesystems, the volumes, and the
drivers:

```text
Application
     |
     v
Filesystem API
     |
     v
Namespace / VFS Service
     |
     +--------------------+
     |                    |
     v                    v
ext4 Service        Other FS Service
     |                    |
     +---------+----------+
               |
               v
         Volume Service
               |
               v
          NVMe Driver
               |
               v
             SSD
```

The namespace service (the VFS, or virtual filesystem) resolves pathnames,
coordinates mounting, and provides a common interface to filesystem
implementations. After a file is open, reads and writes go directly to the
filesystem that owns it.

For example:

```text
/system
/home
/volumes/data
/volumes/backup
```

The namespace does not need to expose the physical storage topology directly.
Each session and each Linux environment gets its own view, built from the
directory handles it was granted. A path cannot climb out of its root.

A filesystem service implements an interface resembling:

```rust
trait FileSystem {
    fn lookup(&self, path: Path) -> Result<Node>;
    fn open(&self, node: Node) -> Result<File>;
    fn read(&self, file: File, offset: u64, size: usize) -> Result<Data>;
    fn write(&self, file: File, offset: u64, data: Buffer) -> Result<usize>;
    fn sync(&self, file: File) -> Result<()>;
}
```

In practice, the protocol needs more operations, versioning, error handling,
locking, cancellation, and transaction semantics.

### Which filesystems

The first filesystem with full Unix semantics is compatible with ext4 and
written for Axiom. Alpine needs links, owners and permissions, and existing
Linux tools can check the result. The [ext4 profile](adr/0056-ext4-feature-profile.md)
specifies which features the reader accepts and refuses. The library inspects
volume health and mounts clean volumes for bounded, read-only access to ext4
metadata and file data.

A writer in the same library follows [ADR 0058](adr/0058-ext4-writes-journal-and-durability.md). It opens a
volume that is clean or that Axiom left behind, replays the journal, and takes over a clean volume
of another system. It changes modes, owners, and times. A change goes to the journal first, and
`sync` makes it durable. After a failed write or flush the volume stays readable and refuses every
change until the next mount. It frees the blocks and the inode of a file without a name, and the
blocks behind the end of a file that became shorter, in bounded steps. A mount finishes these steps
after a power cut. It also writes files, makes them longer, and allocates blocks and inodes. File data
goes to the disk before the metadata that names it, and bytes that a file never had read as zeros. On a
full disk a call fails without a change. The writer creates files, directories, and symbolic links, and it
links, removes, and renames them. Each of these changes is whole after a power cut, or it did not happen.
Before such a change the caller scans the directory in bounded calls, and a scan ends when its answer can
be wrong. The writer cannot add a name to a directory with a hash index, so a call of its own drops the
index first. No filesystem service exists yet, so no program can use the writer. FAT32 and exFAT serve
removable drives and boot partitions.

A native Axiom filesystem can come later. These are the foundational
properties to consider:

- Copy-on-write metadata.
- Checksums for detecting data corruption.
- Snapshots.
- Atomic metadata updates.
- Extents rather than strictly block-by-block allocation.
- Efficient support for solid-state storage.
- Explicit, documented crash-recovery behavior.

The kernel architecture and the filesystem's on-disk format are separate
decisions.

### Durability and snapshots

Storage makes a written promise. When a sync returns, the data and the
metadata needed to reach it are on stable storage. Rename is atomic across a
crash. After a power cut at any point, the filesystem is consistent and synced
data is present. That is the promise PostgreSQL needs.

ext4 has no snapshots, so the volume service provides them, below the
filesystem. Updates, environment upgrades, and backup build on them. A snapshot
undoes a mistake, but it is lost with the disk. A manual full copy to a second
local disk covers that case. The copy is not encrypted, and the tool warns
about it.

---

## 11. Device drivers: replaceable services

This is one of the larger departures from mainstream Linux and NT designs.

Device drivers live in separately isolated user-space processes.

```text
              Device Manager
                    |
          +---------+---------+
          |         |         |
          v         v         v
       NVMe       Network     USB
       Driver     Driver      Driver
          |         |         |
          +---------+---------+
                    |
                    v
              Kernel mediation
                    |
                    v
                  Hardware
```

The kernel provides controlled mechanisms for:

- Mapping device registers.
- Receiving hardware interrupts.
- Configuring DMA mappings through an IOMMU where available.
- Assigning each device, or each group that cannot be isolated apart, to one
  owner.
- Granting a device's own I/O ports on x86-64. The kernel opens each checked
  BAR only for its running driver, through the CPU's I/O permission bitmap.
  The grant or withdrawal waits for confirmation from CPUs that can use the
  driver's address space. The last device close confirms withdrawal before returning.
  Shared or dangerous ports require a mediated kernel call.

The kernel can assign a device today, map its registers for the driver, deliver
its interrupts, and pin memory for it. When the use ends, it takes the registers
and interrupts away, resets the device, and only then lets go of the memory. Only
test images use this. One of them has a driver for a VirtIO disk. While serving its client, it holds
its device, the interrupt, and the client channel. Ports come next
([ADR 0060](adr/0060-device-access-from-user-space.md)).

A driver receives the authority needed to operate its assigned device.

A device manager handles discovering devices, choosing drivers, assigning
resources, restarting recoverable drivers, and coordinating device removal. It
also receives power events such as the power button, the lid, and the battery,
and it quiesces drivers before the machine sleeps.

### With and without an IOMMU

Moving a driver into user space does not automatically make it safe. A device
that can write anywhere in memory can still corrupt anything.

With an IOMMU, a device reaches only the buffers its driver pinned. A faulty
driver is then contained.

Without an IOMMU, a driver that uses DMA is trusted with all of memory. It is
still a separate process and can still be restarted, but it is not contained.
Axiom says so in the boot log and labels the machine's profile as weaker. A
strict profile refuses such drivers instead.

Drivers use the same contract in both cases. They receive device addresses and
must not take them for physical ones. Without an IOMMU the two are equal, and
with one they are not. When a driver stops, the device is quiesced first, and
only then is its memory reused.

---

## 12. The boot process and service life

A complete OS needs to bring all these pieces online in a sensible order.

Axiom uses a staged boot sequence:

```text
UEFI Firmware
          |
          v
Boot loader (one design for x86-64 and ARM64)
          |
          v
Kernel initialization
          |
          +-- Initialize memory
          +-- Initialize interrupts
          +-- Initialize scheduler
          +-- Establish capability system
          +-- Start first process
          |
          v
System Supervisor
          |
          +-- Audit and Event Log
          +-- Process Loader
          +-- Device Manager and drivers
          +-- Volumes, filesystems and Namespace
          +-- Other selected components
          |
          v
Console login (Server)  /  Graphical login (Desktop)
          |
          v
User Applications
```

The first user-space process is a system supervisor, similar in broad purpose
to an init system.

Rather than every service arbitrarily starting other services, service startup
follows a declarative dependency graph, the **system manifest**.

For example:

```toml
[service.network]
program = "netd"
provides = { network = 28, network-config = 4 }
uses = ["log", "audit", "drivers"]
restart = "on-failure"
memory = "2M"
client_room = "24K"
```

A grant is also the dependency, except for the few that a service can do without
at its start. The supervisor launches services in dependency order, gives each
exactly the grants in its entry, and restarts what ends. A tool checks the same
manifest when the image is built, so a missing dependency is found on the build
machine and not at boot. [ADR 0051](adr/0051-system-manifest-and-settings.md)
defines the format.

### When a service fails

A crashed service is restarted without restarting the entire operating system.
The restarted service is a new instance, and nothing pretends otherwise:

- The grants that only it used end with it, and its devices are quiesced. What
  it set up for others, such as an open file or a running program, can go on.
- Its clients see a closed channel, and they reconnect.
- A request that changes something is never blindly repeated. The client
  learns that the outcome is unknown.
- A service that keeps failing is started five times and then stays stopped,
  until an administrator starts it. The rest of the system goes on.

Recovery still depends on reconstructing connections and service state. The
kernel cannot make lost network sessions magically reappear.

The supervisor is the exception. If it dies, the system has failed.

If an essential service cannot start, or fails for good later, the supervisor
opens an emergency console. It never restarts the machine for this reason. It is an ordinary user-space program with recovery commands. It reads
its input through a user-space serial driver. The kernel already supports
the serial ownership handoff in test images. The driver reads a mediated row
and waits on the serial interrupt when the receiver is empty. Closing the
interrupt returns the receiver and its unread bytes to the old console and
wakes waiting readers. COM1 has one receiver lock for the handoff, interrupts,
and line-status reads during output. Panic reporting can still use serial and
the framebuffer after stopping the other CPUs.

---

## 13. Networking

The network service owns the stack: IPv4 and IPv6, TCP, UDP, name resolution,
and routing. Network drivers are separate processes that exchange packets with
it through shared-memory rings.

A socket is a handle. What a program may connect to or listen on depends on the
network handle it was given. The same service enforces the firewall and gives
each Linux environment its own addresses.

---

## 14. The Linux service and its environments

Axiom runs unmodified Linux programs through a user-space Linux service. It
starts with Alpine Linux and its packages. This is how a new system gets a
browser, databases, and languages without waiting for years of ports.

Axiom does not run Linux in a virtual machine for this. That would put a second
operating system beside Axiom instead of running programs on it.

```text
Linux program (unmodified)
      |
      | Linux system call
      v
Kernel (saves state, does not interpret)
      |
      v
Linux Service (one instance per environment)
      |
      v
Axiom native services
```

The kernel forwards each Linux system call or fault to the Linux service, which
reads the program's state, does the work, and resumes it. The service's
handlers do not depend on how calls reach them. If measurements ask for it, a
faster route inside the same process can replace forwarding without rewriting
them. The reports use the fault ports and tickets of [ADR
0050](adr/0050-exceptions-and-foreign-execution.md#foreign-execution). ABI 1.24
builds foreign processes on x86-64 with `int 0x80` and `syscall` forwarding,
start reports, and action 3. ABI 1.25 lets the service copy bytes through the ticket
with `fault_memory_read` and `fault_memory_write`. ABI 1.26 adds
`fault_stop` so a service can stop a foreign thread that keeps running in user mode.
For one guest thread, the service leader issues native stops and handles
deadlines, process end and replies to each stop caller. The worker holds
the marked report until callers release or cancel. A shared lifecycle lock
orders those decisions. The worker forwards ordinary calls without messaging
the leader.
[ADR 0064](adr/0064-forwarding-linux-system-calls.md)
proposes how the first static programs run and how their results are compared
with real Linux.

The x86-64 test images run owned Linux probes and four pinned BusyBox
applets from read-only volumes. A launcher maps each checked image and
initial stack. A separate service builds a fresh tree from the fixture
recipe and answers the start and forwarded calls. The normal release
image omits the test programs and their creation authority.

Only an authorized launcher can put a process in Linux mode. Nothing written
inside an executable file can select it.

### Environments

A **Linux environment** has its own root filesystem, processes, users, and
instance of the Linux service. A native account owns it. Several can run on one
machine.

- On Desktop, each user has one environment.
- On Server, each service or group of services has its own. nginx can live in
  one and PostgreSQL in another.

Environments reach each other only through the network service, under policy,
or through folders that were shared explicitly. Each starts as an independent
copy of an Alpine root. A shared read-only base can come later. An environment
manager owns their start order, limits, networking and restart. Alpine's own
init system is meant to run inside, and a simpler mode runs a single command.

### What Linux authority means

An environment sees only what its native handles allow. Linux root is root of
that environment and nothing more. A crash of the Linux service ends the
programs of one environment. The rest of the system keeps running.

Programs inside one environment are separated from each other only as well as
the Linux service separates them. On Desktop, one user's Linux programs share
an environment and can read each other's files there.

The service implements the Linux sandboxing features that browsers rely on. A
browser with its sandbox turned off is a diagnostic, never a supported
configuration.

### Replacing the Linux userland

The Linux service is a selected component, and Axiom boots without it. Native
tools can replace Alpine's one at a time, because both use the same native
services. Replacing the whole Linux userland changes only the userland.

---

## 15. Display, input, audio, and portals

On x86-64, the kernel uses a supported UEFI framebuffer for bounded boot text.
A future ring-3 display owner takes over drawing. The kernel then touches the
framebuffer only to show a panic. The recovery shell continues to use serial.
[Framebuffer emergency output](adr/0057-framebuffer-emergency-output.md)

Axiom Desktop has its own display service and compositor. Applications draw
into memory objects and hand them over as **surfaces**. The compositor places
them on the screen. Drawing in software is a complete, supported path, and GPU
acceleration is an addition to it.

An input service collects keyboards, pointers and other devices, and the
compositor delivers their events only to the focused window. No native
application can read another's window, keys, or clipboard by default. Taking a
screenshot or recording sound needs a capability. An audio service mixes sound
from several programs.

Keyboard layouts, input methods, high contrast, scalable text, and full
keyboard operation belong to the session itself, not to individual
applications.

Linux graphical programs appear as ordinary windows through a bridge. The
choice between X11 and Wayland for that bridge is open. It also decides how
well Linux windows are kept apart from each other. The native UI toolkit is
open too. Running a complete Linux desktop is a possible experiment, not a
goal.

### Portals

An application does not get the user's files, camera, microphone, or screen by
being started. It asks a **portal**. The portal shows a dialog that the
application cannot forge, and the user picks one file or allows one device. The
application receives a handle to exactly that, and the user can withdraw it.
An ADR settles the details.

Linux applications use the same route. They get a home directory of their own,
separate from the user's native home, and the standard Linux portal interface
is bridged to Axiom's portals. A program that knows nothing about portals needs
an explicit import or export of the file.

---

## 16. Identity and security

Identity and authority are different things in Axiom. Logging in proves who
someone is. What they can do is still a set of handles.

A **session** starts at login with the handles that policy gives that account.
The session has its own job and revocation domain. Logging out revokes
everything it was granted, and waits for a limited time until the kernel and
the services have finished with it. If they have not by then, or if it is not
certain, the logout ends as not confirmed. The outcome is audited if there is
room.

There is no all-powerful user account that applications can become.
Administration uses scoped elevation, which grants one named action on one
named resource, and the audit trail records it. How an SSH login on Server maps
to a native account is open.

A process confined to its handles is sandboxed by construction. The trusted
parts are the kernel, the core services, the services that hold a given
resource, and any DMA driver without an IOMMU.

### Protecting the machine

- **Verified boot** checks a signed chain from the firmware to the kernel, and
  a hash tree covers the system volume. The user enrolls the key in the
  firmware.
- **Rollback protection** refuses a signed image that is older than the accepted
  minimum. It uses a TPM where one is present.
- **Disk encryption** covers data and swap. A passphrase unlocks it early in
  boot, and a TPM can do so optionally. Linux environments never see the keys.

Some machines lack the hardware, and developer images are not signed. They run
under weaker profiles, and Axiom shows which profile is active. It does not
claim protection it cannot provide.

---

## 17. Events and audit

Axiom has one event system. Every component writes structured events into named
channels, and one viewer reads them all, limited by the rights of the person
looking.

Two core services stand behind it, because their duties conflict:

- The **event log** holds ordinary channels. Under a flood it drops events and
  counts what it dropped. It never blocks the system.
- The **audit service** holds the protected security channel. It records who gave
  or took away which authority, and who changed what in the system, in a chain
  where a changed record shows, and a missing one before the newest.

Audit covers a closed list of security-relevant actions, such as the start of
each component with its grants, sessions, elevation, device assignment, and the
end of any of these. [ADR 0053](adr/0053-event-log-and-audit.md) fixes the list.
Passing a handle in an ordinary message, starting a program inside a session, and
reading or writing a file are not on it. When a program withdraws rights that it
made for itself, only the number of such cases is recorded. A
record names the direct actor as the kernel knows it. What a service says about
someone else is stored as a claim.

Space for a record is reserved before the action takes effect. If audit cannot
record, Axiom refuses actions that grant or widen authority, and privileged
changes. Other work continues, and the losses are counted. An administrator can
choose a strict mode that refuses everything audited. The only exceptions are
the audit service's own start and storage work, the emergency console while
audit cannot record, and acts that only take authority away or end a program. The
kernel keeps the record of such an act until audit can take it, or only counts it
if it happened inside a session or a service. What a service reports about an end
can be lost when there is no room, and the loss is counted. A part of the store
and of the kernel's queue is kept for repairs. As long as both have room, a
machine with a full store can restart its services, and an administrator can log
in and free the rest. When the part of the store is full, whoever filled it, the
emergency console opens.

An attacker who controls the whole machine could rebuild the chain. The trail
can therefore be exported to another machine, which keeps its own copy.

One use is a program acting on a person's behalf, such as an AI agent. Its
handles say what it is allowed to do, revocation stops it, and the audit trail
says which rights it was given and when they ended. It does not list each file
that the program read.

---

## 18. Packages, installation, and updates

The native system is not a collection of files that a package manager edits in
place. It is a signed, immutable image called a **generation**, which holds the
kernel, the core services, and the drivers.

1. An update writes a new generation beside the running one and verifies it.
2. The next boot tries it.
3. If the system comes up healthy, the generation is kept. If not, the machine
   returns to the last good one by itself.

One state machine covers both this fallback and rollback protection, so they
cannot contradict each other. A power cut at any moment leaves a generation
that boots. User data is not part of a generation and is never rolled back with
it. Neither are settings. The service that uses a setting owns it, and it writes a
format that every generation which can still start is able to read
([ADR 0051](adr/0051-system-manifest-and-settings.md)).

Native applications come as signed packages. Alpine's package manager, `apk`,
works only inside Linux environments and never touches the native system. An
environment upgrade happens inside a volume snapshot, so it can be undone too.

The installer keeps other operating systems' partitions and boot entries unless
the user says otherwise. A recovery environment can repair or reinstall the
system without depending on the damaged one. The package format and the disk
layout are open.

---

## 19. Editions

Axiom is offered in three editions, built from the same parts by different
manifests.

| Edition | What it is for |
|---|---|
| **Axiom Base** | Building your own system. It boots and starts one program. |
| **Axiom Server** | Running services such as nginx, SSH, or Ruby on Rails with PostgreSQL. |
| **Axiom Desktop** | Everyday graphical use, with a sandboxed browser and ordinary applications. |

Base has two official configurations, one without Linux and one with the Linux
service and a minimal Alpine userland. The package list of the second is open.
Both include networking, which can be removed. Server and Desktop include the
Linux service.

Anyone can write a manifest that takes Axiom's kernel, selects components from
Axiom or elsewhere, and builds a different system.

---

## 20. Source code layout

The repository is organized as follows:

```text
axiom/
|
+-- kernel/
|   +-- src/
|       +-- arch/
|       |   +-- x86_64/
|       |   +-- aarch64/
|       +-- boot/
|       +-- memory/
|       +-- scheduler/
|       +-- objects/
|       +-- capabilities/
|       +-- ipc/
|       +-- interrupts/
|       +-- synchronization/
|       +-- syscall/
|       +-- tests/
|
+-- system/
|   +-- supervisor/
|   +-- process/
|   +-- device-manager/
|   +-- filesystem/
|   +-- logging/
|   +-- audit/
|   +-- networking/
|   +-- identity/
|   +-- display/
|   +-- linux/
|
+-- drivers/
|   +-- storage/
|   +-- network/
|   +-- usb/
|   +-- display/
|
+-- runtime/
|   +-- native/
|   +-- libc/
|   +-- posix/
|
+-- sdk/
|   +-- c/
|   +-- rust/
|   +-- cpp/
|
+-- protocols/
|   +-- kernel-abi/
|   +-- filesystem/
|   +-- device/
|   +-- process/
|   +-- network/
|
+-- tools/
|
+-- tests/
|   +-- kernel/
|   +-- services/
|   +-- compatibility/
|   +-- integration/
|
+-- docs/
```

The top-level areas are binding. The directories below them are indicative,
and [ARCHITECTURE.md](ARCHITECTURE.md) holds the list that the layout check
enforces.

Axiom explicitly enforces that system services communicate through
documented, versioned protocols instead of linking against private kernel
internals.

A key design goal is being able to change the implementation of a service
without breaking every other subsystem.

### Implementation language

The default implementation language is Rust for most code, with carefully
scoped architecture-specific assembly and low-level unsafe code.

That decision does not require using Rust everywhere.

Axiom preserves a C-compatible ABI for interoperability and supports native
libraries written in C, C++, Rust, and other suitable languages.

Rust also does not eliminate all kernel bugs. Memory management, interrupts,
DMA, concurrency, foreign-function interfaces, and unsafe low-level code still
require careful design and testing.

### Licenses follow the boundaries

The kernel, drivers, services, and Axiom's own programs use MPL-2.0. A changed
Axiom file stays open, while a new driver or service in its own files can have
any license. What others build against (the kernel ABI, the protocols, the
native runtime, and the SDK) uses MIT or Apache-2.0. The license of the driver
framework is open. Images that contain Alpine packages come with the sources
those packages' licenses require.

---

## 21. Putting it together: opening a file

This example ties together the runtime, process model, IPC system, capability
model, filesystem, and driver architecture.

Assume a native application calls:

```rust
let file = File::open("/home/alice/notes.txt")?;
```

The conceptual execution path:

```text
Application
    |
    | File::open(...)
    v
Native Runtime (libaxiom-fs)
    |
    | Start from the directory handle it was given
    | Construct FileOpen request
    v
Kernel IPC
    |
    | Deliver message / transferred capabilities
    v
Namespace Service
    |
    | Resolve pathname inside the caller's root
    v
Filesystem Service
    |
    | Check the requested operation
    | Create file resource
    v
Application
    |
    | Receives Handle<File>
    | Reads and writes go straight to the Filesystem Service
    v
Continue execution
```

If the metadata is not cached, the filesystem service may need to access the
volume service and storage driver.

The kernel enforces the validity of capabilities and transferred authority, but
the filesystem service is still responsible for interpreting its files and its
own rules.

The result is a typed file handle that the application can subsequently use
for reading and writing. If the user logs out, the handle is revoked. If the
filesystem service restarts, the handle reports a closed channel, and the
application opens the file again.

A real implementation would optimize this considerably through caching, shared
memory, batching, and direct access to already-open service endpoints.

---

## 22. Deliberately accepted trade-offs

The design is not free of complexity, and this is the part that gets lost in
many microkernel discussions.

### What the architecture gains

- **A consistent resource model.** Applications and services interact through
  typed handles and explicit resource authority.
- **Fault isolation.** Many failures can be contained at the service level
  rather than compromising the entire kernel.
- **Modularity.** Components can evolve or be replaced behind stable
  protocols.
- **Smaller privileged core.** The code with unrestricted hardware and memory
  access is more limited.
- **Answers about authority.** The system can say who may do what, and who did
  it.

### What the architecture costs

- **More communication complexity.** Service interfaces require careful
  handling of IPC, cancellation, partial failures, and version compatibility.
- **Potential performance overhead.** Extra service crossings must be
  addressed through benchmarking, batching, and shared-memory designs.
- **Harder initial development.** A functional kernel, drivers, services,
  runtimes, and development tools are all needed before the OS becomes
  broadly usable.
- **Compatibility engineering.** Existing software relies on accumulated
  operating-system behaviors, not just documented syscall signatures. The Linux
  service is a second large interface to maintain.
- **Limits that depend on hardware.** Without an IOMMU or a TPM, some
  guarantees are weaker, and Axiom has to say so.

---

## 23. What to prove first

The work does not start with a GUI, an application ecosystem, or a novel
filesystem.

It establishes a minimum usable architecture and validates the foundations
before expanding. The order of the work is in the [roadmap](roadmap.md).

An early proof matters more than the rest. IPC, scheduling, and memory
management must perform acceptably together. If the basic communication model
creates substantial overhead, adding thousands of lines of higher-level
services will not resolve the underlying architectural problem.
The [performance gate plan](adr/0065-performance-gate.md) specifies paired
measurements of Axiom and Linux. The TCG smoke boots verify the empty call,
message round trip, same-CPU thread handovers, private-word wakes,
shared memory, maps and unmaps, recoverable write faults, raw Linux
`getuid`, and concurrent RPCs mixed with handle and mapping operations.
Axiom runs `getuid` through its Linux service.
The KVM runner checks host scheduling, clock stability and paired stop
budgets. The laptop measurements are still pending.

The same rule applies to the kernel ABI. Nothing is frozen that has not run
first.

---

## 24. The overarching philosophy

Axiom borrows different ideas from different systems:

| Inspiration | What Axiom adopts |
|---|---|
| Windows NT | Object-based resource management, handles, explicit architectural components, one event system |
| Linux | Practical performance engineering, efficient I/O, broad compatibility ambitions |
| BSD | Coordinated development of the kernel and base operating system |
| Modern microkernels | Small privileged core, explicit authority and isolated services |
| Capability systems | Resource-oriented access and controlled delegation |

The resulting system is not really NT, Linux, or BSD.

It is a **capability-oriented, service-based OS with an object-based native
interface and a carefully controlled privileged core**.

That leads to the most important architectural principle Axiom imposes:

**The kernel provides mechanisms. Services implement operating-system
functionality. Runtimes expose convenient programming interfaces. Applications
should not need to know how the underlying pieces are implemented.**

If those responsibilities stay genuinely separate while performance remains
acceptable, the result is a fairly compelling foundation for a new operating
system.

---

## Origin

This design began as a response to a post by LaurieWired
(<https://x.com/lauriewired/status/2103179716954136708>) arguing that a kernel
designed from scratch today should look closer to Windows NT than to Linux:
explicitly typed resources, one coherent capability model, and an open core
that others can fork and modify behind a stable security and compatibility
contract.
