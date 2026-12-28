# Axiom Architecture

> **Document role:** This document records Axiom's long-term architectural
> direction: system boundaries, resource model, security model, and design
> principles. It should change more slowly than `BUILD_SPEC.md`, but it is not
> immutable. Change it when implementation evidence or a deliberate design
> decision changes the architecture, and capture significant changes in an ADR.

## Reading this document

This document describes the system Axiom is intended to become. It does not
claim that every component exists today. Use these terms consistently:

- **Direction** — desired long-term shape; details remain open.
- **Decision** — accepted constraint that new work should preserve.
- **Implemented** — present in code and verified by tests.
- **Prototype** — temporary mechanism used to reach a testable vertical slice.

Do not describe the prototype as a microkernel while the file systems and
drivers remain kernel resident (§13, ADR 0013).

Implementation status belongs in `status.md`. Near-term work, sequencing, and
acceptance criteria belong in `BUILD_SPEC.md`. This separation lets the build
plan evolve frequently without rewriting the architectural intent after every
milestone.

---

## 1. Goals and non-goals

Axiom is a capability-oriented, service-based operating system with an
object-based native interface and a deliberately small privileged core. It
borrows NT's uniform resource model, BSD's coordinated base-system approach,
and microkernel ideas about isolation and explicit authority.

The project values:

- coherent interfaces over unrelated subsystem conventions;
- explicit authority over ambient global access;
- fault containment and replaceable services;
- a small, reviewable privileged computing base;
- practical performance supported by measurement;
- stable application interfaces without freezing internal implementations;
- an integrated kernel, base system, SDK, tests, and documentation.

Axiom is not initially trying to provide Linux compatibility, POSIX
completeness, production hardware coverage, a desktop environment, or a novel
implementation of every subsystem. The first useful system is a bootable,
inspectable vertical slice.

## 2. System organization

The intended system has four conceptual layers:

```text
+-------------------------------------------------------+
| Applications                                           |
| native programs | compatibility environments | runtimes|
+--------------------------+----------------------------+
                           |
+--------------------------v----------------------------+
| User-space system services                             |
| process | namespace/VFS | filesystems | network | device|
| identity/policy | logging | display | package management|
+--------------------------+----------------------------+
                           |
+--------------------------v----------------------------+
| Native API and versioned service protocols             |
| typed handles | rights | channels | shared memory       |
+--------------------------+----------------------------+
                           |
+--------------------------v----------------------------+
| Privileged kernel                                      |
| execution | address spaces | IPC | capabilities | IRQs |
+--------------------------+----------------------------+
                           |
+--------------------------v----------------------------+
| Architecture and hardware                              |
+-------------------------------------------------------+
```

These are responsibility boundaries, not a requirement that every operation
cross each layer. Fast paths may bypass layers while preserving the same
authority and isolation rules.

During early development, the shell and some future-service logic may run in
the kernel. That is explicitly prototype scaffolding, not the final boundary.

## 3. Privileged kernel boundary

The kernel provides mechanisms that require universal privileged authority or
must enforce isolation:

- CPU and interrupt initialization;
- threads, context switching, and scheduling enforcement;
- address spaces, page tables, and physical-frame ownership;
- kernel object lifetime and per-process handle spaces;
- capability validation, reduction, transfer, and eventual revocation rules;
- low-level IPC, shared-memory grants, waits, notifications, and timers;
- device assignment primitives, interrupt delivery, and IOMMU control.

Policy-heavy facilities—filesystems, networking, identity, device management,
the display server, and most drivers—belong in isolated services when the
required primitives exist.

A mechanism moves into the kernel only when keeping it outside would duplicate
privileged authority, weaken a core invariant, or cause a demonstrated and
unavoidable cost on a critical path. Convenience alone is insufficient.

## 4. Objects, handles, and capabilities

Every protected resource is represented by an object or a service-owned
resource exposed through the same handle model.

```text
resource identity  +  held rights  +  generation  =  capability-bearing handle
```

Kernel objects include threads, address spaces, memory regions, channels,
events, timers, interrupts, and device assignments. Files, sockets, directory
nodes, and similar resources may be implemented by services while presenting
typed handles to clients.

A handle is an opaque token resolved through the holder's protected handle
table. It is never a kernel pointer. Resolution validates:

1. slot existence;
2. generation, preventing stale-slot reuse;
3. expected resource type;
4. required rights;
5. resource liveness and applicable revocation state.

Rights can be reduced when a handle is duplicated or transferred; derived
authority cannot exceed source authority. The final revocation semantics—how
derived grants and in-flight operations are treated—require an explicit ADR
before cross-process delegation becomes stable.

## 5. Native interfaces and compatibility contracts

Axiom distinguishes four contracts:

| Contract | Audience | Stability intent |
|---|---|---|
| Kernel ABI | system runtime and low-level services | small and conservative |
| Native API | applications and language runtimes | stable and ergonomic |
| Service protocol | cooperating OS components | explicitly versioned |
| Driver protocol | device manager and drivers | versioned by device class |

The raw kernel ABI contains mechanism-level operations such as handle close or
duplicate, channel send/receive, memory create/map, thread create/resume, and
wait/signal. It does not contain high-level operations such as opening a path
or making an HTTP request.

The native system libraries provide convenient language APIs, service client
stubs, validation, and asynchronous integration. Compatibility layers adapt
foreign interfaces to native services rather than forcing the kernel ABI to
become POSIX or Linux-shaped.

## 6. IPC and data movement

Typed bidirectional channels are the primary control plane between isolated
components. Channel messages use versioned schemas and can transfer handles
only when the sender owns delegation rights.

Axiom uses three data paths:

- inline channel messages for small control operations;
- shared-memory grants for large payloads without redundant copying;
- shared submission/completion rings for high-throughput asynchronous I/O.

All paths require bounds checking, cancellation behavior, backpressure,
timeouts where meaningful, peer-death reporting, and an ownership rule for
buffers and transferred handles. A protocol is incomplete until its failure
semantics are specified.

## 7. Processes, threads, and scheduling

A process is a composition of protected resources rather than one indivisible
kernel structure:

```text
Process
  +-- address space
  +-- handle/capability space
  +-- runtime and loader metadata
  +-- one or more threads
```

A thread is a schedulable execution context. The kernel enforces safe CPU use;
policy can evolve behind a controlled interface. Intended scheduling classes
include fair, latency-sensitive, real-time, background, and idle. Priority
inheritance, affinity, multicore load balancing, and NUMA policy are later
requirements, not assumptions of the first scheduler.

The prototype begins with cooperative kernel tasks. User threads, preemption,
and external scheduling policy are introduced only after timer, memory, and
execution invariants are tested.

## 8. Memory model

Memory is represented through explicit objects and mappings:

```text
physical frames -> memory objects -> address-space mappings -> process access
```

A memory object owns or names backing pages. An address-space mapping grants a
specified process access at a virtual range with explicit permissions. Sharing
the same object does not require identical mappings or rights.

The kernel owns page-table enforcement, frame accounting, fault entry, and the
invariants preventing aliasing or unauthorized access. User-space pagers may
eventually supply policy for selected memory-object types. Application
allocators manage small allocations inside larger regions and remain outside
the kernel.

Executable memory follows write-xor-execute by default. User pointers are
never dereferenced before range, mapping, permission, and overflow checks.

## 9. Runtime and application environments

Axiom does not couple the kernel to a single programming language. The native
SDK initially supports Rust and a C-compatible ABI. C++ and other languages
can build on that ABI.

Three runtime families are expected:

- native Axiom applications using native libraries and service protocols;
- source-level POSIX compatibility implemented above native services;
- managed runtimes such as the JVM or .NET using the native API.

Linux binary compatibility is a separate project from POSIX source
compatibility. It would require the Linux syscall ABI, executable loading, and
behavioral compatibility rather than only familiar function names.

## 10. Filesystem and namespace architecture

Path resolution and filesystem implementation are service responsibilities:

```text
application -> namespace/VFS service -> filesystem service
            -> block service -> storage driver -> device
```

The namespace/VFS service owns mounts, traversal, and a common node protocol.
Filesystem services own their formats, caching, transactions, and recovery.
Already-open files are referenced by handles so repeated I/O does not require
path traversal.

The preferred eventual native filesystem characteristics are checksummed data
and metadata, atomic metadata updates, extents, snapshots, copy-on-write where
it provides a clear benefit, SSD awareness, and documented crash behavior.
Early Axiom may use an established format behind the protocol.

## 11. Device and driver architecture

Most drivers should become isolated user-space services. The kernel grants a
driver only the authority needed for its assigned device:

- mapped MMIO or port ranges;
- interrupt objects;
- IOMMU-bounded DMA mappings;
- device reset and lifecycle operations.

User space alone does not make a driver safe: unrestricted DMA can defeat
memory isolation. On platforms without an IOMMU, reduced guarantees must be
documented. Early boot and platform-critical code may remain privileged until
a safe handoff exists.

A device manager discovers hardware, matches drivers, grants resources,
supervises failures, and coordinates hotplug and removal.

## 12. Boot and service lifecycle

The intended boot chain is:

```text
firmware -> bootloader -> kernel -> system supervisor
         -> core services -> session/login -> applications
```

The kernel initializes memory, interrupts, execution, and capability state,
then starts one privileged-by-delegation user process: the supervisor. The
supervisor reads a declarative dependency graph, launches services with their
initial capabilities, monitors them, and applies explicit restart policy.

Restartability does not imply transparent recovery. Each protocol must define
what state can be reconstructed, which clients are notified, and which
operations fail when a service restarts.

## 13. Source and ownership boundaries

The coordinated base system lives in one Cargo workspace but preserves
interface boundaries. Every crate and source file lives in exactly one of
these areas:

```text
kernel/                privileged mechanisms: the kernel crate and its libraries
  Cargo.toml, src/     the kernel crate
    main.rs            crate root only: module list, entry point, panic handler
    arch/              x86_64/ (aarch64/, riscv64/ later); all assembly and
                       architecture crates live here (rule 8)
    boot/              bootloader configuration and initialization order
    memory/            frames, paging policy, heap
    scheduler/         threads, scheduling, timer ticks, kernel tasks
    objects/           the object arena, kernel handles, object lifetimes
    capabilities/      rights and delegation policy beyond handle tables
    ipc/               channels, events, shared-memory grants
    interrupts/        architecture-neutral interrupt routing
    synchronization/   kernel locks and wait primitives
    syscall/           the syscall gate's dispatch and user-memory validation
    process/           processes, address-space setup, program loading
    console/           kernel console and the recovery shell
    filesystem/        host for the kernel-resident file systems: the RAM
                       root with the data disk at /disk (ADR 0013, 0017)
    devices/           PCI discovery and kernel-resident drivers' glue
                       (config access, MMIO/DMA memory, clocks; ADR 0016)
    tests/             QEMU test cases (feature-gated, test images only)
  <library>/           host-tested `no_std` kernel libraries (handle-table,
                       object-arena, message-queue, cmos-rtc)
system/                user-space system components
  supervisor/  process/  filesystem/  networking/  identity/
  device-manager/  logging/  shell/  utilities/
drivers/               device-class implementations
  storage/  network/  usb/  display/
  virtio/              the VirtIO transport and virtqueue they share
runtime/               language and compatibility runtimes
  native/  libc/  posix/  linux-compat/
sdk/                   public language bindings and tools
  c/  rust/  cpp/
protocols/             contracts: the kernel ABI and service protocols
  kernel-abi/  filesystem/  device/  process/  network/
tools/                 host tools (one crate per directory) and *.sh scripts
  boot-image/  mkinitramfs/  mkdatadisk/  mkfatdisk/  netpeer/  package-manager/
  debugger/
tests/                 host-driven tests that span components
  kernel/  services/  compatibility/  integration/
docs/                  architecture, build plan, ADRs, invariants, status
LICENSE                MPL-2.0, for every crate that does not say otherwise
LICENSE-APACHE, LICENSE-MIT  for the crates under protocols/ and runtime/native/
docs/LICENSE           CC-BY-4.0, for the documentation
CONTRIBUTING.md        how to build, check and submit a change
SECURITY.md            how to report a vulnerability
about.toml             licenses accepted in a release's third-party notices
.atlas/                project-specific Atlas rules for coding agents
atlas.json             Atlas pack selection and configuration
atlas.lock.json        pinned Atlas pack versions and hashes
.gitattributes         disables line-ending normalization on Atlas files
AGENTS.md              generated coding-agent instructions synced by Atlas
CLAUDE.md              imports AGENTS.md for Claude Code
```

**Rules.**
- **Directories appear with their code.** A directory listed above but not
  in the repository has no code yet. Adding a new directory at any listed
  level, or a new kernel subsystem, is an architecture change: update this
  section and `tools/check-layout.sh` together. There is no catch-all
  `crates/` directory; never recreate one.
- **Kernel subsystems are directories:** `kernel/src/<subsystem>/mod.rs`.
  Only `main.rs` sits directly in `kernel/src/`.
- **Architecture-specific code** (inline assembly, the `x86_64` crate) stays
  under `kernel/src/arch/` (BUILD_SPEC rule 8).
- **Placement follows the component's destination.** Code that is
  scaffolding inside the kernel today lives where its eventual owner will:
  - the VFS, the RAM file system, and the FAT32 backend
    (`system/filesystem/vfs`, `system/filesystem/fat32`);
  - program formats (`system/process/elf-check`, `system/process/initramfs`);
  - PCI discovery (`system/device-manager/pci`) and the VirtIO block driver
    (`drivers/storage/virtio-blk`).

  These are libraries the kernel links until IPC exists (ADR 0013). Their
  kernel glue stays in `kernel/src/`.
- **Package names stay stable when directories move.** The user programs in
  `system/shell/` and `system/utilities/` keep their `user-<name>` package
  names; the directory is the program name. A program's own host-tested
  library may sit inside its directory (`system/utilities/edit/core`).
- **Enforcement:** `tools/check-layout.sh`, the first step of
  `tools/ci.sh`. It checks:
  - every tracked or new file sits in a documented place;
  - every Cargo package is a workspace member, and every member exists;
  - rule 8 holds.

Services communicate through documented protocols rather than private linking
to kernel or peer internals. The kernel-resident libraries above are the
recorded exception until IPC exists. Shared ABI and protocol types stay
independent of private kernel structures. They do not contain implementation
pointers or architecture-specific layout unless the contract requires it, and
each has an explicit `#[repr(...)]`.

Rust is preferred for new kernel and base-system code, with narrowly scoped
assembly and unsafe Rust. A C ABI remains a first-class interoperability
boundary.

## 14. Representative operation: opening a file

The intended path for opening `/home/alice/notes.txt` is:

```text
application
  -> native filesystem API
  -> channel request carrying directory authority + relative path
  -> namespace/VFS traversal and policy
  -> filesystem lookup and resource creation
  -> typed file handle returned with requested rights
  -> later reads use the open handle and shared I/O buffers
```

The kernel validates channel and handle transfers. The namespace and
filesystem services interpret names and filesystem policy. If metadata is not
cached, the filesystem accesses storage through block and driver services.

This example is an architectural test: the design must explain authority,
buffer ownership, cancellation, service failure, and the fast path without
giving the application ambient storage access.

## 15. Security model and trust boundaries

Axiom starts with least authority. A new process receives only handles granted
by its creator or bootstrap policy. There is no universal ambient namespace or
implicit root authority inside every service.

Authentication and policy live primarily in services; enforcement of memory,
execution, handle rights, transfer, and device ownership lives in the kernel.
Human-readable identities and access-control lists may authorize creation of a
capability, but subsequent operations use the granted handle.

Security-sensitive designs require explicit threat models. Capability checks
do not replace validation of message lengths, integer arithmetic, parsers,
resource exhaustion, DMA, side channels, or confused-deputy risks.

## 16. Reliability, observability, and recovery

Isolation is useful only when failures are diagnosable. Kernel and base
services should provide structured events, stable component identities,
monotonic timestamps, bounded logs, crash records, and trace correlation
across IPC.

The system supervisor owns health and restart policy. The kernel reports peer
death and releases or marks owned resources according to explicit lifetime
rules. Critical paths need deterministic timeouts and resource quotas to avoid
turning an isolated failure into system-wide exhaustion.

Debug facilities must not silently become production authority bypasses.
Privileged inspection is represented by explicit rights and can be disabled or
restricted in hardened builds.

## 17. Evolution, trade-offs, and governance

Axiom deliberately accepts more protocol and lifecycle complexity in exchange
for a smaller privileged core, clearer authority, and service fault isolation.
It does not assume that extra boundaries are free. IPC crossings, cache
effects, scheduler interactions, and copies must be measured and optimized
with batching, shared memory, and carefully justified fast paths.

Architectural change follows this rule:

```text
measurement or new requirement
  -> proposed decision and alternatives
  -> ADR for material boundary/invariant changes
  -> update ARCHITECTURE.md
  -> revise BUILD_SPEC.md milestones
  -> implementation and verification
```

`ARCHITECTURE.md` should describe the current intended system, not accumulate
obsolete plans. Git preserves history; ADRs preserve the reasoning behind
major choices. `BUILD_SPEC.md` is intentionally rewritten as the project
progresses. Neither document may claim implementation status without evidence
recorded in tests and `status.md`.

---

## Architectural invariants

These constraints require an ADR to change:

1. Applications and services never receive raw kernel pointers as authority.
2. Rights do not increase through handle duplication or transfer.
3. Architecture-specific mechanisms remain behind narrow interfaces.
4. Kernel policy is minimized; user-space policy cannot bypass kernel
   enforcement.
5. Service protocols define failure, cancellation, versioning, and ownership.
6. Unsafe code states and upholds a local, reviewable invariant.
7. Compatibility environments adapt to the native architecture rather than
   redefining the kernel around legacy interfaces.
8. Documentation distinguishes direction, decision, prototype, and verified
   implementation.
