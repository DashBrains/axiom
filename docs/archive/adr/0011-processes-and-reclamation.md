# ADR 0011: Processes, address spaces, and frame reclamation

- Status: accepted (M9)
- Date: 2026-09-29

## Context

M7 and M8 ran one user program at a time in a single user context. Its
problems:
- the user window lived in the kernel's own page tables;
- user frames were dropped, never freed (invariant F2);
- handle tables stored a fixed enum of boot objects, with no liveness
  tracking.

M9 turns this into kernel-owned process, thread, and address-space objects
that can be created and destroyed indefinitely. It keeps the kernel as the
only parent (a single ramdisk program until M12) and adds no preemption
(M10).

## Decision

**Frame reclamation.**
- The M3 allocator gains a free list, reused before the fresh-frame cursor.
  It is bounded at 1,024 entries so it fits in the static `MEMORY` state.
- `FrameAllocator::free` takes a `Frame` token. It refuses a frame that is
  outside a usable region, is frame 0, is already on the list, or arrives
  when the list is full (that frame leaks and is counted).
- `Frame::reclaim` (unsafe) rebuilds a token only in page-table teardown, for
  a frame just removed from every mapping.
- Statistics add frames in use (allocated minus freed), which the leak checks
  use. `allocated` still counts every hand-out.

**Address spaces.**
- Each address space has its own level-4 table. Its kernel half (entries
  256–511) is copied from the kernel's table, so it shares the kernel's
  lower-level tables. Its user half holds only the user window.
- The kernel's own table never maps user pages. The bootloader's
  identity-mapped entry 0 is not copied into address spaces.
- The first address space freezes the kernel half: `map_data_page` then
  refuses to create a new kernel-half level-4 entry (`KernelHalfFrozen`). Every
  kernel-managed mapping goes under existing entries. The ring-0 stack pool is
  therefore mapped at boot, before any address space exists.
- Entering a program switches CR3 to its address space, and leaving switches
  back. `memory::activate` accepts only the kernel's table or a live address
  space.
- Destroying an inactive address space walks its user half, freeing every
  user page and every page-table frame, then the level-4 table. CR3 has
  already been switched away from it, which flushed its (non-global) TLB
  entries.

**Objects (`kernel/object-arena`, host-tested).**
- A bounded, reference-counted arena with generation-checked `ObjectId`s
  (16-bit index plus 16-bit generation; slots retire at wraparound).
- Every id held anywhere owns one reference: a handle-table entry, and a
  process's references to its address space and thread.
- Releasing the last reference returns the object for destruction.
  Destruction (freeing an address space's frames, a thread's ring-0 stack,
  and a process's handles) runs after the `OBJECTS` lock is dropped, through a
  bounded worklist.
- New kinds in `abi`: `Process = 5`, `Thread = 6`, `AddressSpace = 7`.
  `ObjectKind` codes are frozen (rule 9).

**Processes (`kernel/src/process.rs`).**
- **`spawn(image, grants)`:**
  - validates an ELF first, so a rejected image allocates nothing;
  - reserves a ring-0 stack slot, creates and populates the address space,
    maps the guarded stack, then inserts the address-space, thread, and
    process objects;
  - delegates each grant with `delegate_to`, which requires `DUPLICATE` and a
    subset of rights (H4);
  - returns a kernel handle with READ and ADMIN;
  - releases everything on failure.
- **Entry convention:** the i-th granted handle arrives in the i-th argument
  register (`rdi`, `rsi`, `rdx`, `rcx`). `user-hello` already reads its
  console handle from `rdi`.
- **`wait(process)`:** needs READ. It runs the thread to completion on the
  caller's CPU (no concurrency until M10) and returns the exit or fault
  status. The status stays readable until the handle is closed.
- **`close(process)`:** drops the kernel's reference. The last reference
  destroys the process, its handles, its address space, and its thread.
- **Threads** get a ring-0 stack from a pool of 8 guarded, permanently mapped
  stacks, installed in `TSS.RSP0` before entry. The M7 single entry stack is
  gone.
- **Syscall context:** the running process is tracked as a raw `ObjectId`
  (plus its root). The M7 raw pointer to the context is gone.

**Syscalls (`abi::syscall`), frozen by rule 9.**
- `CLOSE = 3`: `close(handle)`.
- `DUPLICATE = 4`: `duplicate(handle, rights)`. The source must hold
  `DUPLICATE`, and the new rights must be a subset. Unknown rights bits are
  `InvalidArgument`. It returns the new handle in `rdx`.
- `YIELD = 5`: `yield()`, which returns at once until M10.
- `write` now validates pointers against the active address space.
- `spawn` and `wait` stay kernel APIs until a user-space parent exists
  (M12).

**`UserContext`:** now a thin wrapper over a kernel process handle, closed on
drop. The M7 and M8 tests and the `usermode` command run as real processes.

## Consequences

- Programs can be created and destroyed repeatedly with no net growth: the
  `process` case runs 50 cycles, each with a clean exit, a fault, and a
  rejected image.
- At most 16 address spaces, 8 threads (ring-0 stacks), 64 live objects, and
  16 handles per process. Exceeding any limit is `OutOfMemory`.
- A free list over 1,024 entries leaks frames (counted) instead of growing.
- Kernel-managed mappings must go under level-4 entries that exist when the
  first address space is created.
- Still a single running thread, no preemption, and no user-space `spawn` or
  `wait`.
