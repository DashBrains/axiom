# Axiom status

## Current milestone
M11 — VFS and writable RAM filesystem: complete

## Verified
- **Prerequisites** (on `c8c4b76`, before any M11 change): `docs/status.md` recorded M10 complete (preemptible user threads and blocking waits). A clean worktree checkout passed `tools/ci.sh all`: exit 0, 91 host tests, 17/17 QEMU cases.
- `cargo test --workspace --exclude kernel` — pass, 116 host tests: `abi` 14 (3 new), `elf-check` 24, `handle-table` 21, `object-arena` 8, `shell-core` 27, `vfs` 22 (new).
  - **`abi`:** new syscall numbers frozen; error and object-kind codes round-trip; `Stat` and `DirEntry` records encode and decode, rejecting bad kinds, reserved bits, and truncated records; open flags do not overlap rights.
  - **`vfs` paths:** normalization (slashes, `.`, `..`); `..` escape; NUL, control characters, and invalid or truncated UTF-8; the 256-byte, 64-byte-name, and 16-component limits (measured after normalization); name validity.
  - **`vfs` RAM file system:** creation and name-ordered listing; writes across block boundaries read back identically; holes use no blocks; truncate shrinks, extends, and zeroes; seek and append; open options and every type mismatch; unlinked or replaced files live until their last close; a removed but open directory accepts no entries; rename moves, replaces, and refuses cycles; node and entry limits; data-budget and file-size limits with no partial writes; stale ids; an unsupported backend. Every test ends with `RamFs::check`.
- `tools/test-serial.sh fs` — pass (33). A ring-3 syscall proxy, holding only a delegated root directory handle:
  - created `docs`, `docs/sub`, and `docs/notes.txt`;
  - wrote 9,000 bytes in 1,000-byte writes from a buffer crossing a user-page boundary, spanning two file-block boundaries;
  - sought and read everything back identically, including a read across a block boundary, and seeks from each origin;
  - truncated to 5,000 and back up to 6,000 (the regained bytes are zero), then wrote past the end, leaving a hole that reads as zero and has no block (3 blocks in use);
  - listed `/` and `docs` in name order;
  - appended at the end; a duplicate shared the offset, and a second open kept its own;
  - renamed into `docs/sub`, then unlinked the file while it was still open and readable;
  - closed each handle. Each description was reclaimed with its last handle (live `File` objects 3 → 3 → 2 → 1 → 0), and the unlinked node was freed with the last description.

  `RamFs::check` passed, and every count (including file-system usage and live File/Directory objects) was back at baseline.
- `tools/test-serial.sh fs-negative` — pass (33), 67 checks:
  - **rights:** creating or opening with more rights through a read-only directory; `mkdir`, `unlink`, and `rename` through it; writing or truncating a read-only file handle; reading or `stat` through a write-only one; writing through a reduced duplicate; duplicating without `DUPLICATE` or with added rights; `ADMIN`, unknown options, `TRUNCATE` without `WRITE`, and `EXCLUSIVE` without `CREATE`. The file was intact afterwards.
  - **misuse:** `read`, `write`, and `seek` on a directory handle; `readdir` on a file; a file or console handle as a path base; `DIRECTORY` on a file; a file inside a path; `TRUNCATE` on a directory; `unlink` of a directory; `rmdir` of a file or a non-empty directory; `mkdir` over a file; exclusive create of an existing file; a missing name; moving a directory beneath itself; renaming a file over a directory.
  - **paths:** NUL, invalid or truncated UTF-8, control characters, a leading or escaping `..`, an over-long name, path, or depth; renaming onto the base; unmapped, overflowing, and kernel-half path pointers. File-system usage was unchanged afterwards.
  - **capacity:** the 64-entry directory limit, the 128-node limit (usage stops exactly at it), the 512 KiB file-size limit for writes and truncation, and the 1 MiB data budget (a write needing one more block fails and changes nothing; existing data is intact; overwriting allocated blocks still works). When the process handle table fills, a refused open leaves no pin behind. Removing everything restored the usage exactly.
- **Existing cases:** all still pass. `shell` expects the new `objects` line (`4/64 handles … file 0, directory 1); 4 objects live`). `memory` now churns 5 × `HEAP_SIZE` instead of a fixed 2 MiB, since the heap grew.
- **M10 defect found and fixed (console input ownership):** the first Ubuntu 24.04 container run (QEMU 8.2.2) failed the M10 `input` case: `got: xyz` never appeared, and the shell reported `unknown command`. Cause: a reader gave up its claim on input as soon as it was switched in. A reader that reads a line in several calls is runnable, and preemptible in ring 3, between calls. The shell took the rest of the line in that gap, which happened under QEMU 8.2 but not locally. Fix: a thread that has blocked in a console `read` owns the input until it is reaped or killed (`scheduler::console_input_claimed`; ADR 0012 amended, invariant C1 updated). The `sched` case gains a deterministic check: a reader that finished its `read` still owns the input, and reaping releases it. It injects bytes into the input ring with interrupts off (`console::inject_input`, `test-sched` only).
- **Mutation checks** (each reverted; the tests pass again):
  - skipping the "requested rights ⊆ directory rights" check → `fs-negative` fails at `opening with more rights than the directory handle is AccessDenied`;
  - a destroyed `File` object not unpinning its node → `fs` fails the baseline comparison;
  - a failed handle insert not unpinning → `fs-negative` fails at `pins are unchanged`;
  - file handles checked without rights → `fs-negative` fails at `writing a read-only file handle is AccessDenied`;
  - `..` clamped at the base instead of rejected → host tests `dot_dot_cannot_escape_the_base` and `open_options_and_type_mismatches` fail;
  - the data budget not enforced → `data_and_file_size_limits_fail_without_partial_writes` fails;
  - truncate not zeroing the tail → `truncate_shrinks_extends_and_zeroes` fails;
  - rename cycle check removed → `rename_moves_replaces_and_refuses_cycles` fails;
  - unpinned, unlinked nodes never freed → three unlink/replace/rmdir tests fail;
  - the input claim cleared when the reader is switched in (the old M10 behavior) → `sched` fails at `a reader that is not waiting in read still owns the input`.
- `cargo clean` then `tools/ci.sh all` — exit 0: fmt, metadata, 20 clippy runs with `-D warnings` (the workspace plus all 19 kernel test features), 116 host tests, the release image, and 19/19 QEMU cases. `tools/test-serial.sh --release` — 19/19.
- `tools/run-qemu.sh` driven through stdin (normal image):
  - `mem`: 549 frames in use (the 2 MiB heap), heap 7/2048 KiB;
  - `objects`: 4 handles, including `directory 1`;
  - `usermode`: started, `hello from user mode`, exited with 42;
  - `uptime`, `objects` (unchanged), `mem` (still 549 frames in use), then `reboot`.

  No panic or exception.
- **Ubuntu 24.04 container matching the CI runner** (`ubuntu:24.04`, QEMU 8.2.2, source copied without `target/`): `tools/ci.sh all` exit 0 — 20 clippy runs, 116 host tests, 19/19 QEMU cases, including `input`, `sched`, `fs`, and `fs-negative`. The first container run failed `input` and led to the M10 fix below. This run is on the final tree. M10's own container check, which never completed, is covered by it.
- **Reviewed against `docs/ARCHITECTURE.md`:**
  - §4: files and directories are typed handles, resolved through the holder's table, with rights that only shrink;
  - §10 and §14: paths are resolved beneath a directory handle (directory authority plus relative path), and open files are handles, so repeated I/O does no traversal.

  **Recorded deviation:** path resolution and the file system are in the kernel, not in services (no IPC yet). ADR 0013 records it as scaffolding, with the `FileSystem` trait as the seam.

## Changed
- `crates/vfs/` — new crate:
  - `lib.rs`: the `FileSystem` node protocol (mutating operations default to `Unsupported`), the namespace functions, `OpenOptions`, and `OpenFile`;
  - `path.rs`: normalization and name validation;
  - `ramfs.rs`: `RamFs` with `Limits`, `Usage`, and `check`;
  - `tests.rs`: 16 tests (plus 6 in `path.rs`).
- `crates/abi/src/lib.rs` — `ObjectKind::{File, Directory}`; 8 error codes (7–14); syscalls `OPEN` … `RENAME` (8–16); the `fs` module (open flags, seek origins, path limits, `NodeKind`, `Stat`, `DirEntry`); `read`/`write` documented for files; 3 new tests
- `Cargo.toml`, `Cargo.lock`, `crates/kernel/Cargo.toml` — the `vfs` crate; `test-fs` and `test-fs-negative` features
- `crates/kernel/src/fs.rs`, `crates/kernel/src/fs/syscalls.rs` — new: the global `RamFs` (`LIMITS`), `init`/`open_root`/`close`/`usage`/`check`, and the file syscalls
- `crates/kernel/src/usermode.rs` — dispatch for syscalls 8–16; `read`/`write` route `File` handles to the file system; handle and user-range helpers shared with `fs`; `UserContext::delegate`
- `crates/kernel/src/objects.rs` — `Object::File` (an open-file description) and `Object::Directory`; destruction unpins; the root directory boot handle
- `crates/kernel/src/main.rs` — the `fs` module; `fs::init` before `objects::init`
- `crates/kernel/src/memory/heap.rs` — `HEAP_SIZE` 256 KiB → 2 MiB
- `crates/kernel/src/shell.rs` — `objects` reports file and directory handles
- `crates/kernel/src/arch/x86_64/ring3.rs` — the `proxy` test program
- `crates/kernel/src/arch/x86_64/paging.rs`, `crates/kernel/src/memory.rs` — test-only `with_user_page`
- `crates/kernel/src/qemu_tests.rs`, `qemu_tests/proxy.rs`, `qemu_tests/fs.rs`, `qemu_tests/fs_negative.rs` — the syscall proxy driver and the two cases; `Counts` gains file-system usage and File/Directory objects
- `crates/kernel/src/qemu_tests/memory.rs` — churn scaled to the heap size
- `crates/kernel/src/scheduler.rs`, `crates/kernel/src/shell.rs` — M10 fix: a console reader owns the input until it is reaped or killed (`console_input_claimed` replaces `input_reader_waiting`)
- `crates/kernel/src/console.rs` — `push_input` factored out of the receive handler; test-only `inject_input`
- `crates/kernel/src/qemu_tests/sched.rs`, `qemu_tests/input.rs` — the input-claim check; renamed call
- `docs/adr/0012-preemptive-scheduling-and-blocking.md` — input sharing amended
- `tools/test-serial.sh` — `fs` and `fs-negative` cases; the new `objects` line; the new `sched` line
- `docs/adr/0013-vfs-and-ram-filesystem.md` — new
- `docs/invariants.md` — V1–V6 new; P4, A1, A6, H7, U6, O3, and C1 updated
- `README.md` — the new cases and the `vfs` crate
- `docs/status.md` — this ledger

## Decisions
- **Layers:** a protocol-shaped `FileSystem` node interface, namespace functions that walk paths with `lookup`, and open-file descriptions, all in a host-tested `no_std` crate. `RamFs` is the only backend — [ADR 0013](adr/0013-vfs-and-ram-filesystem.md).
- **Capability-style paths:** every path is relative to a `Directory` handle, which acts as its root; `..` cannot escape it. There is no ambient root: the kernel's root handle is delegated — V1.
- **Rights:** no new rights. A directory's `READ` allows traversal and `WRITE` allows modification, and handles opened beneath it never gain rights — V2.
- **Open-file descriptions:** they own the offset and append mode, shared by duplicates and delegation; each `open` is independent. Pins keep unlinked nodes alive until the last close — V3.
- **Bounded, fallible, all-or-nothing:** fixed limits, a 2 MiB heap grown deliberately, and every allocation made before any change — V4.
- **ABI:** `read`/`write` extended to files; syscalls 8–16, object kinds 8–9, and error codes 7–14 frozen (rule 9).
- **Testing from ring 3:** an embedded syscall proxy, driven through a mailbox page, runs every file operation as a real syscall.
- **Console input ownership (M10 amendment):** once a thread blocks in a console `read`, it keeps the input for its lifetime, like a foreground job — ADR 0012.
- **Dependencies:** no external dependencies added (one in-workspace crate, `vfs`).

## Known limitations
- Files live in memory only and are lost at reboot (persistence arrives with M14–M15).
- **Fixed limits:** 128 nodes, 1 MiB of data, 512 KiB per file, 64 entries per directory, 256-byte paths, 64-byte names, and depth 16.
- `readdir` is by index; concurrent changes shift entries.
- Path resolution and the file system run in the kernel (ADR 0013 records this as scaffolding pending IPC). There are no mounts, symbolic links, per-user permissions, `mmap`, or timestamps.
- No user program uses files yet; the kernel shell has no file commands (user tools arrive in M12).
- While a program that has read the console is alive, the kernel shell ignores all input, even after the program stops reading. There is no way to take the input back short of the program exiting or being killed.
- **GitHub CI:** hasn't run M10 or M11 yet (not pushed).

## Next milestone
M12 — initramfs userland and user-space shell, as specified in `docs/BUILD_SPEC.md`; not started.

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
- M7 — ring 3 and validated syscall boundary: complete (commit `4122abf`); no post-M7 plan revision
- M8 — validated static ELF program: complete (commit `e92a6ef`); `BUILD_SPEC.md` then revised for M7–M8 lessons (M9, M10, M12 tightened)
- M9 — process and address-space objects: complete (commit `fce992f`); `BUILD_SPEC.md` then revised (M10 rewritten around M9's single-running-thread model; M12 adds user `spawn`/`wait` syscalls)
- M10 — preemptive user scheduling and blocking waits: complete (commit `c8c4b76`); no post-M10 plan revision; its console-input ownership defect fixed during M11
- M11 — VFS and writable RAM filesystem: complete (commit `0527fad`); `BUILD_SPEC.md` then revised for M10–M11 lessons (M12 gains user `spawn`/`wait` details, program location choice, recovery-console handoff, and resource limits; M14 gains file-system identity, an I/O error code, and name limits; M13, M16, and M22 account for non-preemptible syscalls, console ownership, and the missing user heap)
