# ADR 0004: Memory foundation

- Status: accepted (M3)
- Date: 2026-09-28

## Context

M3 needs a physical-frame allocator built from the bootloader memory map, a
paging abstraction that does not remap unrelated memory, a small heap, and
failure behavior with no undefined behavior. Reclamation, demand paging, and
sophisticated allocators are out of scope.

## Decision

- **Physical access:** the bootloader maps all physical memory at a dynamic
  offset (`mappings.physical_memory = Some(Mapping::Dynamic)`), and paging
  uses `x86_64::OffsetPageTable` over the active CR3 root. No recursive
  mapping and no new page-table root.
- **Frame allocator:** an allocate-only cursor over `Usable` regions in
  memory-map order. It skips frame 0 and any frame overlapping a non-usable
  region, and it has no free path. Frames are non-cloneable `Frame` tokens, so
  ownership moves by value into mappings.
- **Paging API:** `KernelPageTable::map_data_page` adds one 4 KiB kernel data
  mapping (writable, no-execute) and refuses to replace existing mappings.
  Intermediate tables come from the same frame allocator.
- **Heap:** `linked_list_allocator` 0.10.6 (default features off; its
  `Heap` is wrapped in the existing `spin::Mutex`), over a fixed 256 KiB
  range at `0x4444_4444_0000`, mapped at boot. It frees and reuses memory,
  which the test exercises.
- **Errors:** `memory::MemoryError` and `arch::paging::MapError` are
  structured enums. Out-of-memory is `Err`/null, or the default alloc error
  handler panic for infallible allocations. The spec's shared `AxiomError`
  is deferred until the `abi` crate is needed (M6).
- **Invariants** are recorded in `docs/invariants.md`.

## Consequences

- The heap cannot grow; 256 KiB is enough for the prototype's current needs.
- Freed frames are never reused. Acceptable until reclamation is in scope.
- The full physical-memory mapping aliases all RAM; invariant P1 limits its
  use to page-table access.
- The `memory` test consumes every frame, so it must be the last thing its
  image does.
