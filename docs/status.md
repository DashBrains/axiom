# Axiom status

## Current milestone
M3 — memory foundation: complete

## Verified
- `tools/test-serial.sh` before any M3 change — pass, 5/5; M2 prerequisite confirmed on `91aafc1`
- `tools/test-serial.sh` — pass, 7/7 cases (~20 s total):
  - `boot`, `breakpoint`, `panic`, `page-fault`, `double-fault` — unchanged M1/M2 checks, still green
  - `memory` — status 33; serial output:
    - `Axiom: memory 248780 KiB usable in 105 regions, 67/62194 frames allocated, heap 0/256 KiB used`
    - `test memory: heap ok, 10194 values checked, 64 KiB vector spans 17 frames, churned 2048 KiB`
    - `test memory: frames ok, 62127 handed out after 67 at boot (62194 usable), none reserved or repeated, then OutOfFrames`
  - `heap-oom` — status 35; `KERNEL PANIC at …/alloc.rs:691:9: memory allocation of 524288 bytes failed`
- What the `memory` case asserts:
  - **Heap:** `Box`/`String` values; a 64 KiB `Vec` whose pages are all mapped; 2000 live boxes; heap usage returns to baseline after freeing; 2 MiB of allocate/free churn through the 256 KiB heap; `try_reserve` beyond the heap returns `Err`.
  - **Frames:** every frame up to exhaustion is 4 KiB-aligned, non-zero, inside a usable region, overlaps no reserved region, is not a kernel code/data/stack/boot-info frame, and is not a duplicate (bitmap that also includes the heap's frames); after exhaustion, `allocate_frame()` keeps returning `Err(OutOfFrames)`; `allocated == 67 at boot + handed out == usable_frames`.
  - **Reserved probes:** frames behind kernel code, kernel data, kernel stack, and boot info all lie outside every usable region.
- Mutation check — made the allocator ignore region kinds and reserved overlaps: `tools/test-serial.sh memory` failed (`frame 0x100000 is not usable`, status 35); change reverted
- `tools/test-serial.sh --release` and `tools/test-serial.sh` ×2 more — pass, 7/7 each time
- `tools/run-qemu.sh` — pass; normal image printed `Axiom: booted` and the memory summary, no `KERNEL PANIC`, and stayed halted until killed after 12 s
- `cargo clean && cargo build --workspace` — pass
- `cargo clippy --workspace --all-targets -- -D warnings` — pass
- `cargo clippy --workspace --all-targets --features kernel/<f> -- -D warnings` for all seven test features — pass, no warnings
- `cargo fmt --all --check`, `cargo metadata --format-version 1 --no-deps`, `tools/build-image.sh --release` — pass
- No host unit-test crate exists yet; there are no workspace unit tests to run
- Reviewed against `docs/ARCHITECTURE.md` (added after M3 was implemented) — no conflicts: the kernel owns frame accounting and page tables (§3, §8); new mappings are writable and no-execute (W^X, §8); the full physical-memory alias is a prototype mechanism covered by invariant P1

## Changed
- `crates/kernel/Cargo.toml` — adds `linked_list_allocator` and the `test-memory` and `test-heap-oom` features
- `crates/kernel/src/main.rs` — `alloc` crate; `BOOTLOADER_CONFIG` maps all physical memory; boot order is console → arch → memory → banner; prints the `Axiom: memory …` summary
- `crates/kernel/src/memory.rs` — new; `init`, `stats` (the `mem` data source), `allocate_frame`, `translate`, `regions`, and `MemoryError`
- `crates/kernel/src/memory/frame.rs` — new; `Frame` ownership token and the usable-region frame allocator
- `crates/kernel/src/memory/heap.rs` — new; the global allocator (a `linked_list_allocator::Heap` behind `spin::Mutex`); maps the 256 KiB heap at `0x4444_4444_0000`
- `crates/kernel/src/arch/x86_64/paging.rs` — new; `KernelPageTable` (an `OffsetPageTable` over the active CR3), `map_data_page` (add-only, NX), `translate`, and `MapError`
- `crates/kernel/src/arch/mod.rs`, `crates/kernel/src/arch/x86_64/mod.rs` — expose `paging`
- `crates/kernel/src/qemu_tests.rs` — `memory` and `heap-oom` cases
- `crates/kernel/src/qemu_tests/memory.rs` — new; heap and frame-allocator checks
- `tools/test-serial.sh` — `memory` and `heap-oom` cases
- `Cargo.lock` — `linked_list_allocator 0.10.6`
- `docs/invariants.md` — new; frame-ownership, mapping-lifetime, and allocator-initialization/failure invariants
- `docs/adr/0004-memory-foundation.md` — new
- `README.md` — test cases, checks, and boot output
- `docs/status.md` — this ledger

## Decisions
- New dependency `linked_list_allocator =0.10.6` (default features off, so no `spinning_top`) — a simple first-fit heap that frees and reuses memory, wrapped in the existing `spin::Mutex` — [ADR 0004](adr/0004-memory-foundation.md)
- Page tables are reached through a full physical-memory mapping created by the bootloader; the kernel takes over the active tables rather than building new ones — ADR 0004, invariants P1–P5
- The frame allocator is allocate-only, with no free or reclamation; it also skips frames overlapping reserved regions — ADR 0004, invariants F1–F5
- `Frame` is a non-cloneable ownership token, and mapping consumes it — invariant F4
- Mappings are add-only; `AlreadyMapped` is an error, never an overwrite — invariant P3
- A fixed 256 KiB heap, mapped at boot — ADR 0004
- Allocation failure: `Err`/null for fallible APIs; infallible allocations use the default alloc error handler panic (documented fatal path) — invariant A4
- Structured `MemoryError`/`MapError` enums now; the spec's shared `AxiomError` waits for the `abi` crate (M6) — ADR 0004
- The heap and stats sit behind separate locks with a fixed order (`MEMORY` → heap), and exception/panic paths take neither — invariants A5, A6

## Known limitations
- Frames are never freed or reused, and the heap is fixed at 256 KiB with no growth
- `memory::allocate_frame`, `translate`, and `regions` are only used by the `memory` test so far (marked `allow(dead_code)` with a reason)
- The full physical-memory mapping aliases all RAM (read/write); only paging code should use it (invariant P1), but nothing enforces that yet
- The `heap-oom` panic location points into `alloc`, not at the caller
- `HEAP_START` is fixed; a bootloader mapping there would make boot fail with `AlreadyMapped` (fatal) rather than silently overlap
- The shell `mem` command does not exist yet; the data source is `memory::stats()`
- Only verified on macOS arm64 with QEMU 11.1.1 and 256 MiB guest RAM

## Next milestone
M4 — timer and cooperative execution; do not start automatically

## History
- M0 — reproducible project scaffold: complete (commit `3f655f5`)
- M1 — serial boot proof: complete (commit `1fb7770`)
- M2 — exception and panic foundation: complete (commit `91aafc1`)
