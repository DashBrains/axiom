# ADR 0007: ABI types and the handle table

- Status: accepted (M6)
- Date: 2026-09-29

## Context

M6 introduces the shared `abi` crate and a typed object/handle table. The
table must reject invalid slots, stale generations, wrong kinds, and missing
rights, and must support close and restricted duplicate. The spec left three
choices open: the kind-mismatch error, table-full behavior, and generation
wraparound. It also asked for host-testable logic and a record of whether
`abi` uses the `bitflags` crate.

## Decision

- **`protocols/kernel-abi`:** `no_std`, no dependencies, no kernel imports.
  - `Handle(u32)`: bits 0–15 are the slot index, bits 16–31 the generation.
  - `Rights`: a hand-written `u16` newtype rather than `bitflags`, to keep
    `abi` dependency-free. It has READ, WRITE, ADMIN, and DUPLICATE, and
    `from_bits` rejects unknown bits.
  - `ObjectKind`: `repr(u8)`, starting at 1.
  - `AxiomError`: `repr(u32)` with stable codes.
- **Kind mismatch:** a new `AxiomError::WrongKind` variant (code 6), not
  `InvalidHandle`. The holder already knows the handle exists, so a distinct
  error leaks nothing and makes misuse diagnosable.
- **Table full:** `AxiomError::OutOfMemory`, meaning a fixed-capacity resource
  is exhausted. It is not `Busy`, because retrying does not help until
  something is closed.
- **Generations:** they start at 1 (raw handle 0 is never valid) and are
  bumped on close. A slot whose generation would wrap is retired forever, so
  a stale handle can never become valid again. That costs one slot every
  65,535 reuses.
- **Duplicate:** requires the new `DUPLICATE` right, beyond the spec's example
  set of READ, WRITE, and ADMIN, so that "restricted duplicate" is enforced
  rather than nominal. The copy's rights must be a subset of the source's.
- **`kernel/handle-table`:** a generic `HandleTable<T, N>` over a
  kernel-internal reference `T`. It is a const-constructible fixed array with
  lowest-free-slot allocation, and it is host-tested like `shell-core`.
- **Kernel wiring:** `objects.rs` holds a 64-slot table behind `spin::Mutex`
  and registers the boot objects. Each registration is checked by resolving
  the new handle.
  - console: READ | WRITE | DUPLICATE
  - shell task: READ | ADMIN
  - heap region: READ | WRITE

  The kernel keeps these bootstrap handles for later delegation. The
  `objects` command prints counts only.
- **Error mapping:** kernel enums convert at the `abi` boundary.
  - `MemoryError::OutOfFrames` and `MapError::OutOfFrames` → `OutOfMemory`.
  - Initialization-state errors → `Busy`.
  - Bad offsets, addresses, and existing or huge mappings → `InvalidArgument`.
  - `SpawnError::Full` → `Busy`.

## Consequences

- Liveness and revocation (ARCHITECTURE.md §4 step 5) are not implemented.
  Closing a handle never destroys an object or revokes duplicates.
- Lowest-free-slot allocation reuses slots quickly. Generations are what keep
  that safe, and retirement bounds the cost of long-running churn.
- `abi` codes and layouts are the start of the kernel ABI. Changing them after
  M7 exposes them to user code needs care and an ADR.
