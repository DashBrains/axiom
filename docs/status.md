# Axiom status

## Current milestone
M7 — ring 3 and validated syscall boundary: complete

## Verified
- **Prerequisites** (before any M7 change, on `05bd6e2`):
  - `docs/status.md` records M6 complete and the Axiom 0.1 readiness check passing;
  - `tools/ci.sh all` exit 0 (46 host tests, 9/9 QEMU cases).
- **ADR first:** ADR 0009 and the U-series invariants were drafted before any page-table or privilege-transition code, as the spec requires, then finalized after verification.
- **Address layout:**
  - `BOOTLOADER_CONFIG` now uses `dynamic_range_start = 0xffff_8000_0000_0000` and `dynamic_range_end = 0xffff_ff00_0000_0000 - 1`. The bootloader logged `virtual_address_offset: 0xffff800000000000`.
  - The kernel stack moved to the next level-4 entry; the double-fault test hit its guard page at `sp 0xffff808000000fc0`.
  - The heap moved to `0xffff_ff00_0000_0000`.
  - All 9 M1–M6 QEMU cases passed right after the move, before any ring-3 code existed.
  - `usermode::init` verifies at boot that the user window's level-4 entry (1) is unused.
- `cargo test --workspace --exclude kernel` — pass, 56 host tests:
  - `abi` 10 (5 new): user-window edges, straddling ranges, page zero, the kernel half, `u64` overflow, page checks, and that the window lies wholly in level-4 entry 1;
  - `handle-table` 19 (5 new): delegation grants only a subset and only in the destination (demonstrating the numeric collision), escalation rejected, missing `DUPLICATE` rejected, full destination, invalid source;
  - `shell-core` 27.
- `tools/test-serial.sh user` — pass (33):
  - `hello from ring 3` is written through `int 0x80`, and the program exits 7;
  - a 50,000,000-iteration spin in ring 3 took 9 timer ticks, so IRQs taken in ring 3 return to ring 3;
  - afterwards a heap allocation, a second program, and a further tick all succeed (`kernel responsive after 3 user programs`).
- `tools/test-serial.sh user-negative` — pass (33), `24 checks passed`:
  - **Buffers:** valid write; kernel buffer, unmapped buffer, overflowing range, range leaving the window, and length `MAX_WRITE_LEN + 1` all → `InvalidArgument`.
  - **Handles:** stale (delegated then closed) → `InvalidHandle`; wrong kind → `WrongKind`; READ-only console → `AccessDenied`; handle value wider than 32 bits → `InvalidHandle`.
  - **Kernel handle values:** the kernel's shell and heap handle values → `InvalidHandle` in the user table. The run also printed `delegated console value equals the kernel's console value: true`, the collision the spec warned about.
  - **Unknown syscall** → `InvalidArgument`.
  - **Contained faults:** #UD, #GP (`hlt`), #DE, and #SS (a not-present stack segment loaded into SS). A non-canonical stack push is contained too: #GP under QEMU 11.1, and a page fault under QEMU 8.2.
  - **Page faults with the exact CR2:** an unmapped user page; a kernel page (U/S); a write to user code (W^X); executing the user stack (NX); the stack guard page.
  - **Permissions:** the page-table walk reports code as R+X and the stack as R+W+NX; teardown unmaps; kernel code, heap, and data are not user-accessible.
  - **Responsive** afterwards.
- `tools/test-serial.sh shell` — pass (0); `help` lists 8 commands, and `usermode` prints `hello from ring 3` then `usermode: exited with 7` and returns to the prompt.
- **Mutation checks** (each reverted; the case passes again):
  - `write` skipping the per-page mapping check → `user-negative` fails (the kernel faults copying from an unmapped page, the fatal CPL-0 path, which is why U6 exists);
  - user code mapped writable → the W^X assertions fail;
  - the access walk ignoring `USER_ACCESSIBLE` → the supervisor-only assertion fails.
- `cargo clean` then `tools/ci.sh all` — exit 0 (~66 s): fmt, metadata, clippy with `-D warnings` for the normal image and all 11 test features, 56 host tests, the release image, and 11/11 QEMU cases. `tools/test-serial.sh --release` — 11/11.
- `tools/run-qemu.sh` driven through stdin (normal image) — `help`, `usermode` ×2 (each `hello from ring 3`, exit 7), `objects` (still 3/64 kernel handles), `mem`, `echo`, `reboot`; no panic or exception.
- **Ubuntu 24.04 container matching the CI runner** (QEMU 8.2.2, Ubuntu OVMF), `tools/ci.sh all`:
  - First run: `user-negative` failed. QEMU 8.2 reports the non-canonical stack push as a contained page fault, not #GP. The check was changed to assert containment with any fault kind; the dedicated #SS vector test is unchanged.
  - Rerun: `ci.sh exit=0` — all checks, 56 host tests, and 11/11 QEMU cases (`non-canonical stack reported as PageFault`, `24 checks passed`).
- **Reviewed against `docs/ARCHITECTURE.md`:**
  - §3: the kernel owns page tables and privilege transitions.
  - §4: user handles resolve only through the holder's own table, and rights shrink on delegation.
  - §8: user code is W^X, and user pointers are validated (range, overflow, present and user at every level) before dereference.
  - Not yet an address-space object: the user window lives in the kernel's page tables (M9).

## Changed
- `crates/abi/src/lib.rs` — `syscall` module (vector 0x80, `WRITE`, `EXIT`, `MAX_WRITE_LEN = 1024`, `STATUS_OK`, register convention) and `user` module (window constants, overflow-safe `range`, `is_page`), plus 5 host tests
- `crates/handle-table/src/lib.rs` — `delegate_to` (cross-table delegation), plus 5 host tests
- `crates/kernel/src/main.rs` — bootloader dynamic range in the upper half; `usermode::init` at boot
- `crates/kernel/src/memory.rs` — `KERNEL_MANAGED_START` (level-4 entry 510); user-page map/unmap/access, kernel stack mapping with a guard, and level-4 entry check; `MapError::NotMapped` → `InvalidArgument`
- `crates/kernel/src/memory/heap.rs` — `HEAP_START` moved to `0xffff_ff00_0000_0000`
- `crates/kernel/src/arch/x86_64/paging.rs` — `UserPage`/`UserAccess`, `map_user_page` (W^X, `USER` parents), `unmap_user_page` (user window only), a four-level effective-access walk, `fill_frame` through the physical alias, and a level-4 entry check
- `crates/kernel/src/arch/x86_64/gdt.rs` — user data/code segments; TSS in an interior-mutable static with settable `RSP0`; test-only not-present user data segment (`test-user-negative`)
- `crates/kernel/src/arch/x86_64/ring3.rs` — new; naked `enter_user_asm`/`resume_kernel`/`syscall_entry` stubs, `enter`, `exit_to_kernel`, `contain_fault`, `copy_from_user` (SMAP-aware), `SyscallFrame`, `FaultKind`, `UserReturn`, and the embedded test programs (hello, probe, spin, and fault triggers)
- `crates/kernel/src/arch/x86_64/interrupts.rs` — handlers for every user-reachable exception (contained at CPL 3, fatal at CPL 0); the page-fault handler contains user faults; `int 0x80` DPL-3 trap gate
- `crates/kernel/src/arch/x86_64/mod.rs`, `crates/kernel/src/arch/mod.rs` — `ring3` module and `set_kernel_entry_stack`
- `crates/kernel/src/arch/x86_64/serial.rs`, `crates/kernel/src/console.rs` — `write_bytes` for user output
- `crates/kernel/src/usermode.rs` — new; `init` (level-4 entry check, guarded ring-0 entry stack, `RSP0`), `UserContext` (code page, stack with guard, private 16-slot handle table, teardown on drop), `run_hello`, syscall dispatch, and validated `write`
- `crates/kernel/src/objects.rs` — `delegate_console` and `boot_handles`
- `crates/kernel/src/shell.rs` — `usermode` command
- `crates/kernel/src/qemu_tests.rs`, `crates/kernel/src/qemu_tests/user.rs`, `crates/kernel/src/qemu_tests/user_negative.rs` — the `user` and `user-negative` cases
- `crates/kernel/Cargo.toml` — `test-user` and `test-user-negative` features
- `tools/test-serial.sh` — `user` and `user-negative` cases; the shell session adds `usermode` and the 8-command `help` line
- `docs/adr/0009-ring-3-and-syscall-boundary.md` — new
- `docs/invariants.md` — U1–U9 (new); P1, P3, P4, A1, I6, and H4 updated; I8 new
- `README.md` — `usermode` command, `help` line, and the new test cases
- `docs/status.md` — this ledger

## Decisions
- **Layout** ([ADR 0009](adr/0009-ring-3-and-syscall-boundary.md)):
  - bootloader-chosen kernel mappings go in the upper half (entries 256–509) through `dynamic_range_start`/`dynamic_range_end`;
  - kernel-managed mappings go in entry 510;
  - the user window is `[0x80_0000_0000, 0x80_4000_0000)` in entry 1;
  - the bootloader's identity mappings (GDT and context switch) stay in entry 0, untouched (P2 unchanged).
- **Syscall ABI:** `int 0x80` trap gate with DPL 3 (interrupts stay enabled); number in `rax`; arguments in `rdi`, `rsi`, `rdx`; status in `rax`, value in `rdx`; `WRITE = 1`, `EXIT = 2`, `MAX_WRITE_LEN = 1024`. Pointer and length errors are `InvalidArgument`. `syscall`/`sysret` deferred — ADR 0009.
- **`write` checks, in order:** handle, then length, then window range, then user-present mapping at every level; only then a chunked copy — invariant U6.
- **Copy safety:** validation up front instead of fault fix-ups, because nothing unmaps during a syscall on one CPU — U7.
- **Fault containment:** every user-reachable exception vector has a handler; CPL 3 is contained through atomics plus an unwind, and CPL 0 stays fatal — U8.
- **User context:**
  - one context at a time;
  - a private `HandleTable<KernelObject, 16>`;
  - only a WRITE console delegated;
  - teardown in task context on drop — U5 and U9.
- **Ring-0 entry stack:** one guarded 16 KiB stack in entry 510, shared by sequential contexts.
- **`usermode` shell command:** added so a user program returns control to the shell, and so ring-3 support stays reachable (and dead-code-checked) in the normal image.
- **#SS test:** a test-only not-present segment exercises #SS, because QEMU TCG does not raise #SS for non-canonical stacks. That check asserts containment only — ADR 0009.
- **Dependencies:** none added.

## Known limitations
- **Shared address space:** the user window lives in the kernel's page tables. There is no address-space object and only one context at a time (M9).
- **No preemption:** a user program that never makes a syscall or faults stalls the kernel (M10).
- **Leaked frames:** each user run uses about 5 frames that are never reclaimed (for example, 73 → 82 frames after one `usermode`); reclamation is M9.
- **Hand-written programs:** the test programs are assembly embedded in the kernel; ELF loading is M8.
- **SMAP path untested:** the `stac`/`clac` branch of `copy_from_user` is not exercised, because QEMU's default CPU does not enable SMAP.
- **#SS on hardware unverified:** the #SS-from-non-canonical-stack path is only verified to be contained, as #GP or #PF under QEMU TCG.
- **GitHub CI:** hasn't run this work yet (not pushed); the Linux container stands in for it.

## Next milestone
M8 — validated static ELF program; not started. Per the spec, revise `docs/BUILD_SPEC.md` after M7 is accepted, before starting M8.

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
