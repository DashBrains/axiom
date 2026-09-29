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
  offset. That mapping is permanent and never changed by the kernel. It
  aliases all RAM, and the kernel uses it only to reach page-table frames
  (inside `arch::paging`).
- **P2 — Bootloader mappings are never modified.** The kernel image, stack
  (including its guard page), boot info, framebuffer, GDT, and physical-memory
  mappings stay exactly as the bootloader created them.
- **P3 — The kernel only adds mappings, and never replaces one.**
  `KernelPageTable::map_data_page` fails with `MapError::AlreadyMapped` instead
  of overwriting, so no live page changes its backing frame. New mappings are
  kernel-only, writable, and no-execute.
- **P4 — The heap mapping is permanent.** `[HEAP_START, HEAP_START +
  HEAP_SIZE)` (`0x4444_4444_0000`, 256 KiB) is mapped once in `memory::init`
  to 64 fresh frames and never unmapped.
- **P5 — One page-table owner.** `KernelPageTable::active` is `unsafe` and is
  called only from `memory::init` when no other `KernelPageTable` exists. All
  later page-table changes go through the instance stored in `MEMORY`.

## Allocator initialization and failure

- **A1 — Boot order.** `kernel_main` runs `console::init`, then `arch::init`
  (interrupts off, then GDT, TSS, and IDT), then `memory::init`. It then prints
  the banner and memory summary, and finally calls `arch::start_timer`, which
  enables interrupts. Nothing allocates before `memory::init` returns.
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
- **I6 — Unexpected vectors fail loudly.** Only vectors 3, 8, 14, 32, 39, and
  47 have handlers. Every other IRQ line is masked. A vector without an IDT
  entry faults, and that ends in the double-fault panic report rather than
  being silently ignored.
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
- **H4 — Rights never increase.** Duplicate requires `DUPLICATE` on the source
  and grants a subset of the source's rights; anything else is `AccessDenied`
  and allocates nothing.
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
