# Axiom status

## Current milestone
M6 — typed objects and handles: complete

## Verified
- Prerequisites, before any M6 change on `f487393` — `cargo test --workspace --exclude kernel` (27 tests) and `tools/test-serial.sh` (9/9) pass
- `cargo test --workspace --exclude kernel` — pass, 46 host tests:
  - `abi` (5): handle packing and raw round-trip, `Rights` unknown-bit rejection and set operations, `ObjectKind` and `AxiomError` code round-trips;
  - `handle-table` (14): valid lookup; invalid slot (out of range, free slot, raw 0) for get/close/duplicate; forged generation on a live slot; stale generation after reuse; wrong kind checked before rights; denied rights; close and double close; duplicate with reduced rights (source unchanged, the copy lacks `DUPLICATE`); duplicate escalation rejected without allocating; duplicate without `DUPLICATE` rejected; closing one duplicate leaves the other valid; full table for insert and duplicate (and recovery after close); generation wraparound (65,535 cycles, then the slot retires and the table reports full); per-kind statistics;
  - `shell-core` (27): unchanged.
- `tools/test-serial.sh shell` — pass, status 0; `help` → `help  echo  clear  mem  uptime  objects  reboot`; `objects` → `objects: 3/64 handles in use (console 1, task 1, memory 1, channel 0)`; 14 prompts
- Mutation checks, each reverted afterwards:
  - lookup ignores the generation → 3 `handle-table` tests fail;
  - duplicate skips the rights-subset check → `duplicate_cannot_escalate_rights` fails;
  - boot objects never registered → the shell case fails on the `objects` line.
- `cargo clean && cargo build --workspace` then `tools/test-serial.sh` — pass, 9/9 (~26 s); `tools/test-serial.sh --release` and ×2 more — pass, 9/9 each time
- `tools/run-qemu.sh` driven through stdin — the normal image ran `help`, `echo`, `mem`, `uptime`, `objects`, `clear`, and `reboot`, matching the spec's 0.1 target output; QEMU exited and the script returned 0
- `cargo clippy --workspace --all-targets -- -D warnings` and `… --features kernel/<f>` for all nine test features — pass, no warnings
- `cargo fmt --all --check`, `cargo metadata --format-version 1 --no-deps`, `tools/build-image.sh --release` — pass
- **Axiom 0.1 readiness check — pass.**
  - Setup: the M6 working tree was snapshotted as a temporary commit object `cf59f3d` (scratch index; not on any branch), then `git clone` into a temporary directory and `git checkout --detach cf59f3d`, with no `target/`.
  - Following README.md there: `cargo test --workspace --exclude kernel` → 46 passed; `tools/test-serial.sh` → 9/9 (~28 s).
  - The clone was removed afterwards. The snapshot object is unreferenced and will be garbage-collected.
- Reviewed against `docs/ARCHITECTURE.md` §4 — handles are opaque tokens resolved through a table, validated by slot, generation, type, and rights, with rights reduced on duplicate. Step 5 (liveness/revocation) is explicitly not implemented (invariant H7)

## Changed
- `crates/abi/` — new crate (`Cargo.toml`, `src/lib.rs`): `Handle` (16-bit index + 16-bit generation), `Rights` (READ, WRITE, ADMIN, DUPLICATE; unknown bits rejected), `ObjectKind`, `AxiomError` (with `WrongKind`), and 5 host tests
- `crates/handle-table/` — new crate (`Cargo.toml`, `src/lib.rs`): `HandleTable<T, N>` (insert, get, close, duplicate, stats), `TableStats`, and 14 host tests
- `Cargo.toml`, `Cargo.lock` — add both crates to the workspace
- `crates/kernel/Cargo.toml` — depends on `abi` and `handle-table` (paths)
- `crates/kernel/src/objects.rs` — new; 64-slot table behind `spin::Mutex`, `KernelObject` references, boot registration (console, shell task, heap) checked by resolving each new handle, bootstrap handles, and `stats()`
- `crates/kernel/src/main.rs` — `objects::init()` after memory, before the banner and shell (fatal on error)
- `crates/kernel/src/shell.rs` — `objects` command between `uptime` and `reboot`
- `crates/kernel/src/memory.rs`, `crates/kernel/src/task.rs` — `From<MemoryError>`, `From<MapError>`, and `From<SpawnError>` for `abi::AxiomError`
- `tools/test-serial.sh` — `objects` step and checks; seven-command `help` line
- `docs/invariants.md` — handle invariants H1–H7
- `docs/adr/0007-abi-and-handle-table.md` — new
- `README.md` — `objects` command, the shell case, and layout
- `docs/status.md` — this ledger

## Decisions
- `abi` has no dependencies; `Rights` is a hand-written `u16` newtype instead of `bitflags` — [ADR 0007](adr/0007-abi-and-handle-table.md)
- A kind mismatch is the new `AxiomError::WrongKind` (code 6), not `InvalidHandle` — ADR 0007
- A full table is `OutOfMemory` (not `Busy`), since closing a handle is the only remedy — ADR 0007
- Generations start at 1, and a slot is retired at wraparound, so a stale handle never becomes valid again — ADR 0007, invariant H3
- The added `DUPLICATE` right makes duplication a restricted operation; rights only shrink — ADR 0007, invariant H4
- The table logic lives in the host-tested `handle-table` crate (the `shell-core` pattern); the kernel keeps only the glue — ADR 0007
- Boot objects and rights: console (READ, WRITE, DUPLICATE), shell task (READ, ADMIN), heap (READ, WRITE); the kernel keeps the bootstrap handles for delegation in M7 — ADR 0007
- Error mapping at the `abi` boundary: out of frames → `OutOfMemory`; initialization state → `Busy`; bad address or mapping → `InvalidArgument`; `SpawnError::Full` → `Busy` — ADR 0007
- No new external dependencies (two in-workspace crates)

## Known limitations
- No object liveness or revocation: closing a handle never destroys an object or revokes duplicates, and the boot objects live forever (invariant H7)
- No handle operations are reachable from the shell or from user code yet; close and duplicate are exercised only by host tests, and the kernel uses insert, get, and stats
- `BootHandles` is written but not yet read (marked `allow(dead_code)` with a reason; the first reader is M7)
- Lowest-free-slot reuse means a slot's generation advances quickly under churn; retirement costs one slot per 65,535 reuses of that slot
- Only verified on macOS arm64 with QEMU 11.1.1

## Next milestone
M7 — ring 3 and validated syscall boundary, as specified in the post-0.1 roadmap in `docs/BUILD_SPEC.md` (M7–M23); do not start automatically

## History
- M0 — reproducible project scaffold: complete (commit `3f655f5`)
- M1 — serial boot proof: complete (commit `1fb7770`)
- M2 — exception and panic foundation: complete (commit `91aafc1`)
- M3 — memory foundation: complete (commit `efc81cc`); `BUILD_SPEC.md` then revised for M4–M7 (commit `c66916c`)
- M4 — timer and cooperative execution: complete (commit `6145e1f`); no post-M4 plan revision
- M5 — interactive serial shell: complete (commit `4c11799`); `BUILD_SPEC.md` then revised, splitting the old M7 into M7 and M8 (commit `f487393`)
- M6 — typed objects and handles: complete (commit `a9415ac`); Axiom 0.1 reached; `BUILD_SPEC.md` then revised for the post-0.1 horizon (M7, M8)
- After 0.1: CI and tag-driven releases added (`tools/ci.sh`, `.github/workflows/`, [ADR 0008](adr/0008-ci-and-releases.md)). `tools/ci.sh all` verified on macOS (checks) and in an Ubuntu 24.04 container matching the CI runner (all checks, and QEMU 8.2.2 with Ubuntu OVMF, 9/9 cases)
- `v0.1.0` tagged (annotated) on `9f7168e` and pushed, which triggers the release workflow
- `BUILD_SPEC.md` replaced by the post-0.1 roadmap (M7–M23, release horizons 0.2–0.4), with the 0.1 plan archived at `docs/archive/BUILD_SPEC-0.1.0.md`
