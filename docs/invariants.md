# Kernel invariants

Rules that kernel code must preserve. Each names the code that enforces it
and the test that checks it, where one exists. Review this file before
changing memory, paging, or allocation code.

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
  (GDT, TSS, IDT), then `memory::init`, then prints the banner. Nothing
  allocates before `memory::init` returns.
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
- **A5 — No allocation in interrupt, exception, or panic paths.** Those paths
  format straight to serial (`console::force_write_fmt`) and never take the
  heap lock or the `MEMORY` lock, so they cannot deadlock on memory state
  held by the code they interrupted.
- **A6 — Lock order.** Code that holds `MEMORY` may take the heap lock
  (`memory::stats`), but never the reverse. The global allocator takes only
  the heap lock.
