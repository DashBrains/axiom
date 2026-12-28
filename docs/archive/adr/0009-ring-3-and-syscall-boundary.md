# ADR 0009: Address layout, ring 3, and the syscall boundary

- Status: accepted (M7). Drafted before any page-table or privilege code, and confirmed by the M7 tests.
- Date: 2026-09-29

## Context

M7 runs code in ring 3 behind a validated syscall boundary. At 0.1.0, every
kernel mapping sat in the lower canonical half: the image at `0x100_0000_0000`,
the stack at `0x180_0000_0000`, the heap at `0x4444_4444_0000`, and the
dynamic physical-memory alias. Bootloader 0.11 also identity-maps two
context-switch pages and the GDT frame. Only #BP, #PF, and #DF had handlers,
and a page fault always panicked.

Bootloader facts (from `bootloader-x86_64-common` 0.11.17):
- The kernel is a position-independent executable. With
  `kernel_base = Dynamic`, it is placed in the first free level-4 entry, and
  so are the stack, boot info, framebuffer, and physical-memory alias.
  `dynamic_range_start` marks every entry below it as used, and
  `dynamic_range_end` every entry above it.
- The only identity mappings are the context-switch pages and the GDT frame.
  Both are physical RAM addresses, so they sit in level-4 entry 0
  (`[0, 512 GiB)`). No configuration option moves them.

## Decision

**Address layout.**

| Region | Range | Owner |
|---|---|---|
| Bootloader identity mappings (GDT, context switch) | level-4 entry 0 | bootloader, unchanged (P2) |
| User window | `[0x0000_0080_0000_0000, 0x0000_0080_4000_0000)`, level-4 entry 1, 1 GiB | user contexts |
| Bootloader dynamic mappings (image, stack, boot info, framebuffer, physical alias) | `[0xffff_8000_0000_0000, 0xffff_ff00_0000_0000)`, entries 256–509 | bootloader |
| Kernel-managed fixed mappings (heap, ring-0 entry stack) | level-4 entry 510, from `0xffff_ff00_0000_0000` | kernel |

- The user window lies entirely in level-4 entry 1, so it cannot overlap the
  identity mappings in entry 0, and page zero is excluded. `usermode::init`
  checks that entry 1 is unused at boot.
- `abi::user::range(start, len)` is the single overflow-safe check that
  `[start, start + len)` lies in the window.
- The identity mappings stay (invariant P2 is unchanged), so this is the
  "place the window above them" option from `BUILD_SPEC.md`.

**Privilege transition.**
- **GDT:** kernel code, kernel data, user data, user code (DPL 3), then the
  TSS. The user data/code order is the one a later `sysret` would need.
- **TSS:** lives in an interior-mutable static, so `RSP0` can be set after
  memory is up. `RSP0` points at a dedicated 16 KiB ring-0 entry stack in the
  kernel-managed region, with an unmapped guard page below it. The
  double-fault IST stack is unchanged.
- **Entering ring 3:** `enter_user` saves the kernel's callee-saved
  registers, `RFLAGS`, and stack pointer, then `iretq`s with:
  - user `CS`/`SS` at RPL 3;
  - `RFLAGS = 0x202` (IF=1, IOPL=0, and AC, NT, and TF clear);
  - every other general register cleared, except the entry arguments.

  The TSS has no I/O permission bitmap, so `in`, `out`, `cli`, `sti`, and
  `hlt` in ring 3 raise #GP.
- **Returning to the kernel:** `exit` and contained faults return to
  `enter_user`'s caller by restoring the saved stack pointer, registers, and
  `RFLAGS`. The ring-0 entry stack frames are abandoned.

**Syscall ABI (`abi::syscall`), frozen by rule 9.**
- **Gate:** `int 0x80`, an IDT trap gate with DPL 3. The CPU switches to
  `TSS.RSP0`. It is a trap gate, so interrupts stay enabled while a syscall
  runs and slow serial output doesn't hold off the timer.
- **Registers:**
  - `rax` holds the syscall number;
  - arguments go in `rdi`, `rsi`, `rdx`, then `r10`, `r8`, `r9`;
  - the result is `rax` = status (0 for success, otherwise an `AxiomError`
    code) and `rdx` = value.
- **Numbers:** `WRITE = 1`, `EXIT = 2`. Unknown numbers return
  `InvalidArgument`.
- **`write(handle, ptr, len)`:** returns the byte count in `rdx`. It checks,
  in order:
  - the handle in the caller's table: `InvalidHandle`, `WrongKind` unless
    `Console`, or `AccessDenied` without `WRITE`;
  - `len > MAX_WRITE_LEN` (1024): `InvalidArgument`;
  - the range lies in the user window: `InvalidArgument`;
  - every page is present and user-accessible at all four levels:
    `InvalidArgument`.

  Only then does it copy, in bounded chunks.
- **`exit(code)`:** never returns to user code.
- **`syscall`/`sysret`:** deferred until a benchmark justifies it (rule 10).

**User context.**
- **Contents:** the mapped user pages, a private `HandleTable<KernelObject, 16>`,
  and the exit or fault result. One context runs at a time, and the ring-0
  entry stack is shared across contexts because they run sequentially.
- **Delegation:** the only delegation is a console handle with `WRITE`,
  through the new `HandleTable::delegate_to`. That call requires `DUPLICATE`
  on the source, grants a subset of the source's rights, and inserts into
  another table.
- **Handle values:** they are resolved only in the user's own table. Both
  tables allocate from slot 0 with generation 1, so numeric values collide;
  values are identifiers, not secrets.
- **Teardown:** runs in task context when the context ends. It drops the
  handle table (closing every handle) and unmaps the user pages. Frames are
  not freed until M9, so each run leaks a few frames. That is safe, because a
  frame that is never reused cannot be aliased.

**Fault containment.**
- **Handlers:** every exception a ring-3 program can raise has one: #DE, #DB,
  #OF, #BR, #UD, #NM, #TS, #NP, #SS, #GP, #PF, #MF, #AC, #XM.
- **From CPL 3:** the handler records the kind, `rip`, `CR2` (for #PF), and
  the error code in atomics, then unwinds to `enter_user`'s caller. It takes
  no locks and allocates nothing.
- **From CPL 0:** the same vectors keep the fatal panic path.
- **Double faults:** always fatal.

**Copying from user memory.** The pages are validated up front; there are no
fix-ups. One CPU runs one context, and nothing unmaps its pages while a
syscall runs, so a validated page cannot fault mid-copy. SMAP is honored with
`stac`/`clac` if firmware enabled it.

## Verification notes

- **Placement:** with the dynamic range set, the bootloader placed the kernel
  image at `0xffff_8000_0000_0000` and its stack in the next level-4 entry.
  All M1–M6 cases pass unchanged after the move, including the stack guard in
  `double-fault`.
- **#SS under QEMU TCG:** hardware raises #SS for a non-canonical stack
  access, but QEMU's TCG does not. QEMU 11.1 raises #GP, and QEMU 8.2 (the CI
  runner) raises a page fault with the non-canonical address in CR2.
  - To exercise the #SS vector itself, the `test-user-negative` image alone
    adds a not-present ring-3 data descriptor to the GDT and loads it into SS
    from ring 3. That raises #SS on both QEMU versions.
  - The non-canonical stack check requires only containment, with any fault
    kind, and reports which vector it saw.
  - Normal images have no such descriptor.
- **Shell command:** the kernel shell gained `usermode`, which runs the hello
  program and returns to the prompt. That is the spec's "returns control to
  the kernel shell", and it keeps ring-3 support reachable (and dead-code
  checked) in the normal image.

## Consequences

- The kernel image, stack, boot info, framebuffer, and physical alias now
  live in the upper half. The heap moves to `0xffff_ff00_0000_0000`
  (invariant P4 changes).
- Paging gains unmapping, but only for pages in the user window. Kernel
  mappings stay add-only (invariant P3 changes).
- The physical alias is also used to initialize a freshly allocated frame
  before it is mapped (invariant P1 changes).
- A user program that never makes a syscall or faults stalls the kernel,
  because nothing preempts it. That is accepted until M10.
- Frames used by user contexts are leaked until M9's reclamation.
