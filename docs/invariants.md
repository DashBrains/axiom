# Kernel invariants

Rules that kernel code must preserve. Each names the code that enforces it
and the test that checks it, where one exists. Review this file before
changing memory, paging, allocation, or interrupt code.

## Physical frame ownership

- **F1 — Only usable frames are handed out.** `memory::FrameAllocator`
  returns only whole 4 KiB frames that lie inside a `Usable` region of the
  bootloader memory map. It never returns physical frame 0, and it skips any
  frame that overlaps a non-usable region, even if the firmware map has
  overlapping entries. Enforced in `memory/frame.rs`; checked by the
  `memory` test case, which exhausts the allocator.
- **F2 — Each frame is handed out at most once.** The allocator walks the map
  monotonically and never revisits a frame. There is no frame deallocation
  yet: once handed out, a frame belongs to its owner for the kernel's
  lifetime. Checked by the `memory` test with a bitmap over every frame
  handed out, including the heap's frames.
- **F3 — Reserved memory is never allocatable.** The kernel image, kernel
  stack, boot info, bootloader page tables, framebuffer, and all firmware
  regions are non-usable in the memory map, so F1 excludes them. The `memory`
  test translates probes in kernel code, kernel data, the kernel stack, and
  boot info, and requires each frame to lie outside every usable region.
- **F4 — Ownership is a token.** A `memory::Frame` can only be created by the
  allocator and is neither `Copy` nor `Clone`. Code that maps or stores a
  frame consumes the token, and dropping a token leaks the frame instead of
  freeing it.
- **F5 — One allocator per memory map.** `FrameAllocator::new` is `unsafe`
  and is called only from `memory::init`, under the `MEMORY` lock, when no
  allocator exists.

## Mapping lifetimes

- **P1 — Physical memory is mapped at a fixed offset.** `BOOTLOADER_CONFIG`
  (in `main.rs`) asks the bootloader to map all physical memory at a dynamic
  offset in the upper half (ADR 0009). That mapping is permanent,
  supervisor-only, and never changed by the kernel. It aliases all RAM, and
  the kernel uses it (inside `arch::paging`) only to reach page-table frames
  and to initialize a freshly allocated frame before it is mapped (U3).
- **P2 — Bootloader mappings are never modified.** The kernel image, stack
  (including its guard page), boot info, framebuffer, GDT, and physical-memory
  mappings stay exactly as the bootloader created them.
- **P3 — Kernel mappings are add-only, and no mapping is ever replaced.**
  `map_data_page` and `map_user_page` fail with `MapError::AlreadyMapped`
  instead of overwriting, so no live page changes its backing frame. Kernel
  mappings are kernel-only, writable, and no-execute, and are never removed.
  The only removals are user pages inside the user window
  (`unmap_user_page`, which refuses any other address) at user-context
  teardown (U9).
- **P4 — The heap mapping is permanent.** `[HEAP_START, HEAP_START +
  HEAP_SIZE)` (`0xffff_ff00_0000_0000`, the start of the kernel-managed
  level-4 entry 510, 256 KiB) is mapped once in `memory::init` to 64 fresh
  frames and never unmapped. Entry 510 also holds the ring-0 entry stack
  (U4), which is likewise permanent and has an unmapped guard page below it.
- **P5 — One page-table owner.** `KernelPageTable::active` is `unsafe` and is
  called only from `memory::init` when no other `KernelPageTable` exists. All
  later page-table changes go through the instance stored in `MEMORY`.

## Allocator initialization and failure

- **A1 — Boot order.** `kernel_main` runs `console::init`, then `arch::init`
  (interrupts off, then GDT, TSS, and IDT), then `memory::init`,
  `objects::init`, and `usermode::init` (ring-0 entry stack and `RSP0`). It
  then prints the banner and memory summary, and finally calls
  `arch::start_timer`, which enables interrupts. Nothing allocates before
  `memory::init` returns.
- **A2 — Initialization runs once.** A second `memory::init` returns
  `MemoryError::AlreadyInitialized`. If initialization fails, `kernel_main`
  panics with the `MemoryError` (fatal path below).
- **A3 — Allocation before initialization fails safely.** The heap starts as
  an empty `linked_list_allocator::Heap`, so any early allocation returns
  null and follows the failure rules in A4.
- **A4 — Allocation failure is an error or a documented fatal path, never
  undefined behavior.** The global allocator returns null when it cannot
  satisfy a layout. Fallible APIs (`Vec::try_reserve`, and the `Result`s from
  `memory::allocate_frame` and `map_data_page`) report an error. Infallible
  allocation (`Box::new`, `vec!`) reaches the default alloc error handler,
  which panics with `memory allocation of N bytes failed`. The panic handler
  then halts, or exits QEMU with status 35 in test images. Checked by the
  `memory` (`try_reserve`) and `heap-oom` test cases.
- **A5 — No allocation in interrupt, exception, or panic paths.** Exception
  and panic paths format straight to serial (`console::force_write_fmt`).
  None of these paths takes the heap lock or the `MEMORY` lock, so they cannot
  deadlock on memory state held by the code they interrupted. IRQ handlers are
  stricter still (I1).
- **A6 — Lock order.** Code that holds `MEMORY` may take the heap lock
  (`memory::stats`), but never the reverse. The global allocator takes only
  the heap lock.

## Interrupt context

- **I1 — IRQ handlers only touch atomics and the PIC.**
  - The timer handler (vector 32) does three things: `clock::tick` (one atomic
    add), `task::wake` (one atomic store), and EOI.
  - The spurious IRQ 7/15 handlers (vectors 39 and 47) read the PIC's
    in-service register and send an EOI only when 8259 rules require it.
  - IRQ handlers never allocate, print, take any lock (console, `MEMORY`, or
    heap), or run task code. Tasks run only from the executor, never in
    interrupt context.
- **I2 — Interrupts are enabled exactly once, and only when fully set up.**
  - `arch::init` disables interrupts on entry.
  - `arch::start_timer` enables them only after the IDT (with IRQ vectors) is
    loaded, the PICs are remapped to vectors 32–47 with every line masked
    except IRQ 0, and the PIT is programmed.
  - A second call does nothing.
  - PIC and PIT programming happens only there, with interrupts disabled.
- **I3 — No lock is shared with an interrupt handler.** Because of I1,
  interrupts may arrive while task code holds any lock without risking a
  deadlock. A future lock that an IRQ handler must take has to be held with
  interrupts disabled for its whole critical section, and needs an update
  here first.
- **I4 — The idle path cannot lose a wake.**
  - The executor checks the wake flag with interrupts disabled, then halts
    with `sti; hlt`. `sti` takes effect only once `hlt` has begun, so an
    interrupt that is already pending still ends the halt.
  - The `timer` test checks both halves: tasks keep making progress (the CPU
    wakes), and there are at most `2 × ticks + 2` rounds (the CPU sleeps).
- **I5 — Terminal paths run with interrupts disabled.** The panic handler
  and `arch::reboot` disable interrupts first, and `halt_forever` is
  `cli; hlt`, so timer interrupts cannot wake or disturb a stopping kernel.
- **I6 — Unexpected vectors fail loudly.**
  - The IDT has handlers for exceptions 0, 1, 3–8, 10–14, 16, 17, and 19,
    the IRQ vectors 32, 39, and 47, and the syscall gate 0x80.
  - Every other IRQ line is masked.
  - A vector without an IDT entry faults. From CPL 0, that ends in the panic
    path. From CPL 3, it is contained (U8); gates other than 0x80 have DPL 0,
    so `int n` from ring 3 raises a contained #GP.
- **I8 — Ring 3 enters the kernel on its own stack.** Interrupts and
  exceptions taken in ring 3, and the `int 0x80` trap gate, switch to `RSP0`
  (the guarded ring-0 entry stack). The timer handler behaves the same from
  either ring and returns to ring 3 with `iretq`. Syscalls run with
  interrupts enabled; they may take normal locks, because no kernel code
  holding one is suspended while user code runs (U5).
- **I7 — Handlers keep no FPU/SSE state.** The kernel target
  (`x86_64-unknown-none`) uses soft-float and no red zone, so
  `x86-interrupt` handlers need not save SIMD registers, and they cannot
  corrupt data below the interrupted stack pointer.

## Console and shell

- **C1 — Serial input is read only in task context.** The shell task polls
  COM1's data-ready bit through `console::try_read_byte`, under the console
  lock. No interrupt handler reads the UART, and COM1's IRQ stays masked.
- **C2 — Input handling is bounded.** Each shell poll takes at most 64 bytes,
  so a missing UART (which reads as 0xFF, always "ready") or a flood of input
  cannot monopolize the executor. The line editor stores at most 128
  characters, drops excess input without touching its buffer, and never
  allocates.
- **C3 — Command logic is outside the entry point.** `kernel_main` only
  starts `shell::run`. Commands live in the static table in `shell.rs`, and
  the generic parts are in `shell-core`.
- **C4 — Only `arch::reboot` drives the 8042 controller.** It pulses the reset
  line and falls back to a triple fault through an empty IDT. It never
  returns.

## Handles and objects

- **H1 — Handles are opaque tokens.** An `abi::Handle` is a 32-bit value
  (bits 0–15 slot index, bits 16–31 generation), never a pointer. The
  `KernelObject` reference it resolves to never leaves the kernel, and the
  `objects` command prints only counts: no indices, generations, or
  addresses.
- **H2 — Every lookup validates in order.** `HandleTable::get` checks that the
  slot exists and is occupied, and that the generation matches (both
  `InvalidHandle`). It then checks the kind (`WrongKind`) and the required
  rights (`AccessDenied`). Close and duplicate apply the same slot and
  generation check first. Checked by the `handle-table` host tests.
- **H3 — A stale handle never becomes valid again.** Generations start at 1,
  so the raw value 0 is never valid. Close bumps the slot's generation. A slot
  whose generation would wrap past 65535 is retired permanently rather than
  reused. Checked by the stale-reuse and wraparound host tests.
- **H4 — Rights never increase.** Duplicate within a table, and delegation
  into another table (`delegate_to`), both require `DUPLICATE` on the source
  and grant a subset of the source's rights. Anything else is `AccessDenied`
  and allocates nothing. A delegated handle is valid only in its destination
  table. Checked by the `handle-table` host tests and the `user-negative`
  case.
- **H5 — Bounded and allocation-free.** The kernel table has 64 slots in a
  static array. When it is full, insert and duplicate return `OutOfMemory`.
- **H6 — Task context only.** The `TABLE` lock is taken only from task context
  (boot, `objects::stats`), never from interrupt, exception, or panic paths.
  No other lock is held while it is taken, and `objects` copies the statistics
  out before printing.
- **H7 — No liveness or revocation yet.** The boot objects (console, shell
  task, heap) live forever. Closing a handle affects only that handle: it does
  not destroy the object or revoke duplicates. ARCHITECTURE.md §4 step 5 is
  not implemented.

## User mode

Established in M7 (ADR 0009). The `user` and `user-negative` QEMU cases and
the `abi`/`handle-table` host tests check these rules.

- **U1 — The user window is the only user-accessible memory.**
  - The window is `[0x0000_0080_0000_0000, 0x0000_0080_4000_0000)`, all in
    level-4 entry 1, which the kernel and bootloader leave unused.
  - Only pages inside it are ever mapped with `USER_ACCESSIBLE`. Every kernel
    mapping, the heap, and the physical alias stay supervisor-only.
  - `abi::user::range` is the single overflow-safe window check.
- **U2 — W^X for user pages.** User code pages are present, user, and
  executable, but not writable. Read-only pages (ELF rodata) are neither
  writable nor executable. User data and stack pages are writable and
  no-execute. No user page is both writable and executable. An unmapped
  guard page sits below every user stack.
- **U3 — User frames are initialized before mapping.** A frame is zeroed, and
  code is copied into it, through the physical alias while the kernel still
  owns its `Frame` token exclusively. Only then is it mapped into the window.
  User code never sees stale memory contents.
- **U4 — Entering ring 3 grants no privilege.** The `iretq` frame uses RPL-3
  selectors and `RFLAGS = 0x202` (IF=1, IOPL=0, and AC, NT, and TF clear).
  General registers are cleared, except the documented entry arguments. The
  TSS has no I/O bitmap, so privileged instructions raise #GP (checked by
  the `user-negative` case). `TSS.RSP0` points at a dedicated 16 KiB ring-0
  entry stack with an unmapped guard page below it.
- **U5 — No kernel locks are held in ring 3.** The caller of `enter_user`
  holds no lock while user code runs. One user context runs at a time.
- **U6 — Syscalls validate everything before acting.** For `write`, that
  means the handle (through the caller's own table), the length bound, the
  window range, and user-present mappings at all four levels. Only then is
  anything copied. Unknown syscall numbers return `InvalidArgument`.
- **U7 — Validated user pages cannot fault mid-copy.** On one CPU, with one
  context and no unmapping while its syscall runs, a page validated at the
  start of a syscall stays mapped until it returns. This is why copies need
  no exception fix-ups.
- **U8 — User faults are contained.** Every exception taken with CPL 3 in the
  saved frame records its reason in atomics (no locks, no allocation) and
  unwinds to `enter_user`'s caller. The same exceptions from CPL 0 stay
  fatal, and a double fault is always fatal.
- **U9 — Teardown runs in task context.** When a context ends, its handle
  table is dropped and its user pages are unmapped by the owning code after
  the unwind, never inside an exception handler. Unmapped user frames are not
  reused before M9 (F2), so they cannot be aliased.
- **U10 — Program images are untrusted, and the ramdisk is read-only.** The
  boot ramdisk is bootloader-owned memory (non-usable frames, never handed
  out), mapped supervisor-only in the kernel's half. The kernel records it
  once in `loader::init` and only ever reads it. Every byte of an image is
  treated as hostile until `elf_check::validate` accepts it.
- **U11 — Validation precedes mapping.** `loader::load` maps nothing until the
  whole image passes validation: header, program header table, and every
  `PT_LOAD` segment against the window, the stack reservation, alignment,
  W^X, page-level overlap, the entry point, and the page budget. A rejected
  image leaves nothing mapped, and a mapping failure after validation tears
  down the partial context (U9). Checked by the `elf-check` host tests and
  the `elf-malformed` case.
- **U12 — Loaded segments keep W^X and zero-fill.**
  - Each page's kind comes from the validated segment permissions: R+X →
    code, R → read-only, R+W → data.
  - Only the segment's file-backed bytes are copied; the rest of each zeroed
    frame is the BSS.
  - No two segments share a page, and no segment touches the stack or its
    guard page.
  - Checked by the `elf` case, which compares the hardware-level access of
    every mapped page with the segment's permissions.
