# Axiom Build Specification

> **Document role:** This is Axiom's living execution plan. It is expected to
> change as milestones are completed and the implementation teaches us more.
> Milestones may be revised, split, reordered, added, or removed. Current
> milestone state belongs in `docs/status.md`; listing a milestone here does
> not mean it has been started or completed.

## Relationship to the architecture

`docs/ARCHITECTURE.md` describes Axiom's long-term design direction and the
boundaries the project is trying to preserve. It changes slowly and
deliberately. This file translates that direction into the next buildable,
testable increments and changes much more often.

When the two documents disagree:

1. Do not silently force the implementation to match either document.
2. Record the conflict in `docs/status.md`.
3. If the long-term design changed, update `ARCHITECTURE.md` and add an ADR.
4. If only sequencing or implementation detail changed, update this file.

No milestone in this file is complete by default. Completion requires the
acceptance criteria to be run and recorded in `docs/status.md`.

## Current planning horizon

**Axiom 0.1 is reached** (M0–M6, commit `a9415ac`; the readiness check is
recorded in `docs/status.md`). The kernel boots under UEFI in QEMU, prints
diagnostics, and runs a serial shell with seven commands:

```text
Axiom 0.1
axiom> help
help  echo  clear  mem  uptime  objects  reboot
axiom> echo hello
hello
axiom>
```

`Axiom 0.1` is the user-facing banner. The machine-checked boot marker stays
`Axiom: booted`, and the `boot` test case keeps asserting that it appears
exactly once.

The next horizon is the first post-0.1 architecture step: running code in
ring 3 behind a validated syscall boundary (M7), then loading it from a
static ELF (M8). This is still a small, modular monolithic prototype, not the
capability-based microkernel described in `ARCHITECTURE.md`.

Target: `x86_64`, UEFI boot, QEMU, serial console.  Defer GUI, networking,
disk filesystems, USB, SMP, POSIX, and hardware-driver breadth.

---

## Design decisions

| Area | Prototype decision | Why | Record |
|---|---|---|---|
| Language | Rust nightly (pinned), narrowly scoped `unsafe` | Makes low-level work possible while containing memory-unsafety | `rust-toolchain.toml` |
| Boot | UEFI via `bootloader` 0.11 and a host `boot-image` tool; QEMU/OVMF | Faster than an in-house boot protocol; every build step stays visible | ADR 0001 |
| Platform | x86_64 only | Avoids multi-architecture work before core invariants exist | — |
| Console | COM1 serial; locked writer plus exception-safe writer; polled input | Reliable under QEMU and easy to capture | ADR 0003, ADR 0006 |
| Exceptions | IDT plus a GDT/TSS whose IST stack serves double faults; fatal exceptions use the panic path | Stack overflow is diagnosable; one fatal reporter | ADR 0003 |
| Memory | Frame allocator + paging over the bootloader's physical-memory mapping; fixed linked-list heap | Real frame ownership from the start; heap with free/reuse | ADR 0004, `invariants.md` |
| Timer | 8259 PIC + PIT at 100 Hz; the interrupt handler only touches atomics | Port I/O only; no MMIO mapping needed yet | ADR 0005 |
| Execution | Kernel-resident cooperative tasks; fixed-capacity round-robin executor that sleeps between rounds | Gets an interactive shell working before user-mode/ELF complexity | ADR 0005 |
| Shell | Hardware-independent logic in the host-tested `shell-core` crate; kernel glue in `shell.rs` | Edge cases get unit tests; the kernel stays thin | ADR 0006 |
| Handles | `abi` types (dependency-free) + a host-tested `handle-table` crate; 64 slots; slot → generation → kind → rights validation | Opaque, validated authority from the start | ADR 0007, invariants H1–H7 |
| Testing | One QEMU image per case, selected by a `test-*` feature; `isa-debug-exit` 33/35; the interactive shell is driven over a pipe; host tests for logic crates | Deterministic, scriptable pass/fail | ADR 0002, 0003, 0006 |
| Kernel shape | Small, modular monolithic prototype evolving toward service isolation | A practical bootstrap path; do not pretend it is a microkernel on day one | ARCHITECTURE.md |

### Non-negotiable rules

1. The system must keep booting after every completed milestone.
2. Every low-level `unsafe` block needs a nearby safety comment.
3. No user-space pointers or raw integer IDs become trusted authority.
4. Keep architecture-specific code below a narrow `arch/x86_64` boundary.
5. Use versioned traits/protocol types at service boundaries; do not couple modules through private structures.
6. Optimize only after a reproducible benchmark exists.
7. Changes to memory, paging, allocation, interrupt-context, console, handle, or user-mode rules update `docs/invariants.md` in the same milestone.
8. `abi` layouts and error codes are an interface. Once user code depends on them (M7), changing one needs an ADR.

---

## High-level shape

```text
                 +-----------------------------+
                 |  User program (ring 3, M7+)  |
                 +--------------+--------------+
                                | syscall (validated handles, pointers)
                 +--------------v--------------+
                 |     Shell and tiny apps      |
                 | help / echo / mem / objects  |
                 +--------------+--------------+
                                |
                 +--------------v--------------+
                 |        Kernel services       |
                 | console | command | clock    |
                 +--------------+--------------+
                                |
                 +--------------v--------------+
                 |       Core kernel layer      |
                 | boot | memory | interrupts   |
                 | tasks | objects | handles    |
                 +--------------+--------------+
                                |
                 +--------------v--------------+
                 | x86_64 / UEFI / QEMU hardware|
                 +-----------------------------+
```

The shell is a kernel task.  Later, its command parser can be retained while
its execution moves into a first user process.  This avoids throwing away the
earliest work.

---

## Repository layout

Current layout, with planned additions marked:

```text
axiom/
├── Cargo.toml                 # workspace only
├── rust-toolchain.toml        # pinned nightly, components, x86_64-unknown-none
├── .cargo/config.toml         # per-package feature unification (ADR 0001)
├── crates/
│   ├── kernel/                # no_std kernel binary, forced to x86_64-unknown-none
│   │   └── src/
│   │       ├── main.rs        # boot orchestration and panic handler only
│   │       ├── arch/x86_64/   # port I/O, serial, GDT/TSS, IDT, PIC/PIT, paging, reboot, QEMU exit
│   │       │                  #   planned (M7): user segments, syscall gate, ring-3 entry/exit
│   │       ├── console.rs     # locked COM1 console, exception-safe writer, input
│   │       ├── memory.rs      # frame allocator, heap, stats (+ memory/)
│   │       ├── clock.rs       # tick counter and uptime
│   │       ├── task.rs        # cooperative executor
│   │       ├── shell.rs       # shell task and kernel command table
│   │       ├── objects.rs     # kernel object registry and handle table
│   │       ├── qemu_tests.rs  # feature-selected QEMU test cases (+ qemu_tests/)
│   │       ├── usermode.rs    # planned (M7): user window, checked user copies, syscall dispatch
│   │       └── loader.rs      # planned (M8): ELF validation and mapping
│   ├── boot-image/            # host tool: kernel ELF (+ ramdisk, M8) -> UEFI disk image
│   ├── shell-core/            # no_std, host-tested: console trait, line editor, dispatch
│   ├── abi/                   # no_std, host-tested: Handle, Rights, ObjectKind, AxiomError
│   │                          #   planned (M7): syscall numbers
│   ├── handle-table/          # no_std, host-tested: bounded handle table
│   ├── <elf-check crate>/     # planned (M8): no_std, host-tested ELF header/segment validation
│   ├── user-hello/            # planned (M8): statically linked ring-3 program
│   └── protocol/              # planned (post-M8): IPC request/response schemas
├── tools/
│   ├── build-image.sh         # kernel + UEFI image (--release, --test, --test-case)
│   ├── qemu-env.sh            # shared QEMU/OVMF discovery
│   ├── run-qemu.sh            # the documented build-and-run command
│   └── test-serial.sh         # QEMU test-case runner (including the interactive shell case)
├── docs/
│   ├── ARCHITECTURE.md
│   ├── BUILD_SPEC.md
│   ├── invariants.md
│   ├── status.md              # milestone ledger maintained by coding agents
│   └── adr/
└── README.md
```

Interrupt, descriptor-table, and privilege-transition code lives under
`arch/x86_64/`. Arch-neutral modules hold only state and logic that non-arch
code consumes.

Keep `abi` deliberately boring: handle values, rights, errors, and (from M7)
syscall numbers.  It must not import kernel implementation modules.

The kernel crate cannot run host tests: it is forced to a bare-metal target
and its binary has `test = false` (ADR 0001). Hardware-independent logic that
deserves unit tests goes in a small `no_std` library crate that also builds
for the host. `shell-core`, `abi`, and `handle-table` all follow this pattern:
`#![cfg_attr(not(test), no_std)]`, no external dependencies, and the kernel
supplying anything hardware-specific. Pointer-range arithmetic (M7) and ELF
validation (M8) should follow it too.

---

## How to use this document with a coding agent

Put this file at `docs/BUILD_SPEC.md` in the repository. At the start of a
milestone, use a fresh agent session and give it this instruction:

```text
Read AGENTS.md, docs/ARCHITECTURE.md, docs/BUILD_SPEC.md, and docs/status.md.
Implement only milestone M<N> as it is currently specified. Follow its scope,
acceptance criteria, and stop conditions. Do not begin the next milestone.
Verify the result and update docs/status.md before finishing.
```

The agent must inspect the repository before editing. Existing code and tests
are authoritative; this document defines direction, not permission to replace
working code wholesale. If a milestone's prerequisites are not actually
complete, the agent must stop, document the mismatch, and avoid compensating
with unrelated implementation.

Every run ends with `docs/status.md` containing:

```markdown
## Current milestone
M<N> — <name>: complete | blocked

## Verified
- `<command>` — pass/fail and one-line result

## Changed
- `<path>` — purpose

## Decisions
- Decision and short rationale; link an ADR if architectural

## Known limitations
- Concrete limitation or `None added`

## Next milestone
M<N+1> — <name>; do not start automatically
```

An agent may fix a regression it introduced during the current milestone. It
must not opportunistically refactor unrelated code, upgrade dependencies, or
implement a future milestone.

After a milestone is accepted, revise this document before starting the next
one. Incorporate what was learned, tighten vague acceptance criteria, and
change the remaining roadmap when evidence justifies it. Preserve useful
history in Git and ADRs rather than keeping obsolete milestone text here.

---

## Current milestone plan and acceptance tests

**Current state:** M0–M6 are complete, and together they are Axiom 0.1 (see
`docs/status.md`). M7 and M8 are planned and not started. This table is a
planning horizon, not a permanent roadmap.

| Milestone | Build | Visible proof | Explicitly defer |
|---|---|---|---|
| M0 ✓ | Workspace, toolchain, image builder, QEMU runner | One documented command builds and starts QEMU | Kernel features |
| M1 ✓ | UEFI entry, serial output, controlled QEMU exit | Script observes `Axiom: booted` | Input and allocation |
| M2 ✓ | Exceptions, IDT, panic path | Intentional breakpoint returns; panic test reports success | IRQ devices and recovery |
| M3 ✓ | Memory-map parsing, frame allocator, small heap | Frame and allocation tests pass in QEMU | Swapping and reclamation |
| M4 ✓ | PIT timer IRQ and cooperative executor | Two tasks make progress; uptime advances | Preemption and SMP |
| M5 ✓ | Serial input, line editor, command shell, interactive test harness | Script executes `help` and `echo hello` | Files and external programs |
| M6 ✓ | `abi` crate, typed object and handle table, `objects` | Rights/stale-handle tests pass; `objects` works | Delegation and IPC |
| M7 | Upper-half kernel layout, ring 3, `int 0x80` syscalls, user-fault containment | Embedded user code calls `write`/`exit`; bad pointers, bad handles, and user faults are contained | ELF loading, multiple processes |
| M8 | Static ELF loader; `hello` delivered as a ramdisk | User program prints and exits; malformed ELFs are rejected | POSIX and dynamic linking |

M7 must not begin unless its prerequisites below are verified.

---

## Completed milestones

The original instructions are in Git history: M0–M3 in
`git show c46f585:docs/BUILD_SPEC.md`, M4–M5 in
`git show c66916c:docs/BUILD_SPEC.md`, and M6 in
`git show f487393:docs/BUILD_SPEC.md`. What they left behind:

| Milestone | Commit | Result | Record |
|---|---|---|---|
| M0 — reproducible scaffold | `3f655f5` | Pinned nightly, workspace, `boot-image`, `tools/run-qemu.sh` | ADR 0001 |
| M1 — serial boot proof | `1fb7770` | COM1 writer, `Axiom: booted`, test-mode QEMU exit, `tools/test-serial.sh` | ADR 0002 |
| M2 — exceptions and panic | `91aafc1` | GDT/TSS with IST, IDT (breakpoint, page fault, double fault), allocation-free panic path, locked console | ADR 0003 |
| M3 — memory foundation | `efc81cc` | Usable-only frame allocator with `Frame` tokens, add-only paging, 256 KiB heap, `memory::stats()` | ADR 0004, `invariants.md` F/P/A |
| M4 — timer and executor | `6145e1f` | PIC/PIT at 100 Hz, atomic-only IRQ handler, `clock`, round-robin executor with a lossless `sti; hlt` idle | ADR 0005, invariants I1–I7 |
| M5 — serial shell | `4c11799` | `shell-core` (27 host tests), polled input, six commands, 8042 `reboot`, interactive `shell` case | ADR 0006, invariants C1–C4 |
| M6 — objects and handles | `a9415ac` | `abi`, `handle-table` (19 host tests), boot objects, `objects` command, fresh-clone 0.1 check | ADR 0007, invariants H1–H7 |

Checks that must stay green:
- the host unit tests (`cargo test --workspace --exclude kernel`, 46 tests at
  0.1);
- the QEMU cases `boot`, `breakpoint`, `panic`, `page-fault`, `double-fault`,
  `memory`, `heap-oom`, `timer`, and `shell`.

### Lessons carried forward

- **QEMU exit statuses:** `isa-debug-exit` cannot produce status 0. Test success
  is 33, and the panic path's failure is 35. `reboot` resets through the 8042,
  which under `-no-reboot` exits with status 0. The exit device is compiled only
  into test images (ADR 0002).
- **Shared crates:** a dependency shared by the kernel and host crates can leak
  host-only features (such as `std`) into the kernel. Per-package feature
  unification in `.cargo/config.toml` handles this; keep it when adding
  dependencies.
- **Host scripts:** tools must run under macOS bash 3.2:
  - no `timeout(1)`, no associative arrays, no fractional `read -t`;
  - guard empty-array expansion under `set -u`;
  - use `grep -a` on serial transcripts, which contain control characters.
- **Mutation checks:** for invariant-checking tests, break the invariant on
  purpose once and confirm the test fails before trusting it. Done in every
  milestone since M3; record each in `status.md`.
- **Clean builds:** verify from a clean `cargo clean` build, because a cached
  build can hide feature-unification or dependency problems.
- **Timer everywhere:** every image runs with the timer on, so all cases
  exercise interrupts. QEMU's TCG clock is emulated time: count ticks, never
  measure wall-clock rates.
- **Serial input timing:** input must be sent only after the first prompt.
  COM1 initialization clears the UART FIFOs, and earlier input is lost.
- **Dead code:** the normal image is the dead-code authority, and test images
  allow dead code crate-wide. An API used only by tests gets a narrow
  `allow(dead_code, reason = …)`.
- **Kernel address layout:** every kernel mapping sits in the lower canonical
  half: the kernel image at `0x100_0000_0000`, its stack at `0x180_0000_0000`
  (with a guard page below), the heap at `0x4444_4444_0000`, and the dynamic
  physical-memory alias. `BootloaderConfig::mappings` can move them:
  `kernel_base`, `dynamic_range_start`/`dynamic_range_end`, and the
  individual mappings. The kernel's own `HEAP_START` constant is separate.
- **Handler coverage:** only #BP, #PF, and #DF have handlers today.
  - Any other exception ends in a double fault.
  - A page fault always panics.
  - That is fine while every fault is a kernel bug, but not once ring-3 code
    can fault.
- **Kernel-side handle operations:** close and duplicate are exercised only by
  host tests so far, and M7 is their first kernel caller.
- **Fresh-clone check for uncommitted work:** snapshot the working tree as a
  commit object through a scratch index
  (`GIT_INDEX_FILE=… git add -A; git write-tree; git commit-tree`). Then
  `git clone` into a temporary directory and check out that object. The real
  index and branches stay untouched (used for the 0.1 check).

---

## First code architecture

### Console contract

```rust
pub trait Console {
    fn write_str(&mut self, text: &str);
    fn try_read_byte(&mut self) -> Option<u8>;
}
```

Implemented:
- **Trait:** lives in `shell-core`; the kernel's `SerialConsole` implements it
  over `console.rs`.
- **Output:** a spin-locked global, plus `force_write_fmt` for exception and
  panic paths (ADR 0003).
- **Input:** polled from the shell task, at most 64 bytes per poll (ADR 0006,
  invariants C1 and C2).

The upgrade path is the COM1 IRQ with a fixed-size ring buffer. Take it only
when a test or real hardware shows input loss.

### Tasks

```rust
pub trait Task {
    /// Returns true only when the task is permanently complete.
    fn poll(&mut self, cx: &mut TaskContext) -> bool;
}
```

Implemented (ADR 0005):
- **Slots:** fixed capacity, borrowed `&mut dyn Task` slots, round-robin.
- **Pacing:** about one round per timer tick when idle.
- **`TaskContext`:** carries only the tick count.

With no preemption, a ring-3 program that runs inside a task's poll (M7)
blocks the executor until it makes a syscall that returns control.

### Objects and handles

Implemented (ADR 0007, invariants H1–H7):
- **`Handle(u32)`:** bits 0–15 are the slot index and bits 16–31 the
  generation; generation 0 is never issued.
- **`Rights`:** READ, WRITE, ADMIN, and DUPLICATE, as a hand-written `u16`
  newtype.
- **`ObjectKind`:** Task, Channel, MemoryRegion, and Console.
- **`HandleTable<T, N>`:**
  - lookup checks slot and generation (`InvalidHandle`), then kind
    (`WrongKind`), then rights (`AccessDenied`);
  - close bumps the generation and retires the slot at wraparound;
  - duplicate needs DUPLICATE and grants a subset of rights;
  - a full table returns `OutOfMemory`.
- **Kernel table:** 64 slots in `objects.rs`. The kernel holds bootstrap
  handles for the console (READ, WRITE, DUPLICATE), the shell task (READ,
  ADMIN), and the heap (READ, WRITE).

Liveness and revocation are not implemented.

### Errors

```rust
pub enum AxiomError { InvalidHandle = 1, AccessDenied = 2, OutOfMemory = 3, Busy = 4, InvalidArgument = 5, WrongKind = 6 }
```

Implemented in `abi` with stable codes. Subsystems keep their own detailed
enums internally (`MemoryError`, `MapError`, `SpawnError`) and convert at the
boundary (ADR 0007). From M7, syscalls return these codes to user code.

Avoid `unwrap()` in kernel paths except in tests that intentionally halt.

---

## Boot and run loop

```text
UEFI firmware
  -> bootloader loads kernel, maps all physical memory
  -> kernel: console -> GDT/TSS/IDT -> memory (frames, paging, heap) -> objects
  -> kernel prints `Axiom: booted` and the memory summary
  -> kernel starts the PIT timer and enables interrupts
  -> executor runs ShellTask, which prints `Axiom 0.1` and prompts
  -> command dispatches to an in-kernel service; result prints to serial
```

Commands (all implemented):

| Command | Behavior | Data source |
|---|---|---|
| `help [command]` | List commands, or describe one | command table |
| `echo <text>` | Print text | — |
| `clear` | Emit ANSI clear sequence | — |
| `mem` | Report discovered/allocated memory statistics | `memory::stats()` |
| `uptime` | Report timer ticks and elapsed time | `clock::uptime()` |
| `objects` | Report handle table statistics | `objects::stats()` |
| `reboot` | Reset via the 8042 (QEMU exits under `-no-reboot`) | — |

The shell is a command dispatcher: `shell-core` provides dispatch, and the
kernel's `shell.rs` holds the static command table. Command logic never goes
in the kernel entry point.

---

## Development environment

Documented in `README.md` with exact versions:

```text
rustup, which installs the pinned nightly from rust-toolchain.toml
  (rust-src, llvm-tools-preview, rustfmt, clippy, x86_64-unknown-none)
QEMU (qemu-system-x86_64) with x86_64 edk2/OVMF firmware
bash 3.2 or newer, mkfifo, grep, sleep
```

The run command directs serial output to the host terminal and disables
graphics.

Required checks before declaring a milestone complete:

```text
cargo fmt --all --check
cargo clippy --workspace --all-targets -- -D warnings
cargo clippy --workspace --all-targets --features kernel/<f> -- -D warnings   # every test-* feature
cargo test --workspace --exclude kernel
tools/build-image.sh --release
tools/test-serial.sh                         # every QEMU case
tools/run-qemu.sh                            # normal image: drive the shell by hand or via stdin, end with `reboot`
```

### Adding a QEMU test case

1. Add a `test-<name> = ["qemu-test"]` kernel feature and count it in the
   at-most-one check in `qemu_tests.rs`.
2. Implement the case in `qemu_tests.rs` (or `qemu_tests/<name>.rs`). Success
   ends in `ExitCode::Success` (33); expected fatal behavior ends in the panic
   path (35).
3. Add the case to `tools/test-serial.sh`, with its expected status and exact
   line patterns, and to the README table.
4. Assert on counts and exact lines, never on wall-clock time.

To extend the interactive session instead:
- add steps to `shell_steps` in `tools/test-serial.sh`;
- add their expected lines to the `shell` branch of `check_case`;
- note that the expected prompt total is derived from the step count.

---

## Milestone instructions

Each subsection is the complete scope for one agent run. The short invocation
under “How to use this document” is sufficient; the agent reads the relevant
subsection here.

### M7 — ring 3 and the syscall path (post-0.1)

**Prerequisites:**
- `docs/status.md` records the passing Axiom 0.1 readiness check.
- `cargo test --workspace --exclude kernel` and `tools/test-serial.sh` pass
  on the current tree.

**Step 1 — decide the layout before any code.** Extend `docs/invariants.md`
with user-mode rules (a U-series), and record the address layout in an ADR:
- **Kernel mappings:** move every kernel mapping to the upper canonical half
  (`0xffff_8000_0000_0000` and above):
  - `BootloaderConfig::mappings.kernel_base` (image);
  - `dynamic_range_start`/`dynamic_range_end` (stack, boot info,
    framebuffer, physical-memory alias);
  - the kernel's `HEAP_START`.

  Confirm the result from the bootloader log and a translation check.
- **User window:** a fixed range in the lower canonical half, sized for the
  prototype and with page 0 excluded. "Is this a user range?" becomes one
  checked function over `[start, start + len)` that rejects overflow.
- **Fallback:** if a mapping cannot move, stop and record why. Then reserve
  an explicit user window that no kernel mapping can use, and prove it (for
  example, the M3 translation probes).

The M1–M6 cases (especially `page-fault`, `double-fault`, and `memory`) must
stay green after the move.

**Step 2 — scope.**
- **Syscall mechanism:** use `int 0x80`, an IDT gate with DPL 3. The CPU
  switches to `TSS.RSP0` on entry, which avoids STAR MSR segment ordering,
  `swapgs`, and manual stack switching. `syscall`/`sysret` is deferred until a
  benchmark justifies it (rule 6), and the ADR records this.
- **Descriptor tables:**
  - add ring-3 code and data segments to the GDT;
  - set `TSS.RSP0` to a dedicated kernel stack for ring-3 → ring-0
    transitions (with a guard page, or a documented size bound);
  - the double-fault IST stays.
- **Paging:**
  - user mappings set `USER_ACCESSIBLE` and follow W^X: code is read-execute;
    data and stack are read-write and no-execute;
  - kernel mappings, the heap, and the physical-memory alias stay
    supervisor-only;
  - user frames come from the frame allocator as `Frame` tokens (ownership
    rules F1–F5 apply).
- **Entry and exit:** `enter_user(entry, stack)` saves the kernel context and
  `iretq`s to ring 3. `exit`, or a contained user fault, returns to
  `enter_user`'s caller, with the exit code or fault reason, on the kernel
  stack it came from.
- **Syscall ABI in `abi`:** fixed numbers, arguments in registers, and the
  result as a value or an `AxiomError` code.
  - `write(handle, ptr, len)` resolves `handle` with kind `Console` and right
    `WRITE`, validates `[ptr, ptr + len)` against the user window and its
    `USER` mappings, bounds `len` (for example 4 KiB), and copies before
    printing.
  - `exit(code)`.
  - Unknown numbers return `InvalidArgument`.
- **Delegation:** the user program's console handle is made with
  `duplicate(console, WRITE)` (the first kernel use of duplicate) and closed
  on exit.
- **User-pointer copies:** prefer validation up front (walk the page tables
  and check `USER` and permissions) over fault fix-ups. On one CPU with no
  concurrent unmapping, validated memory cannot fault mid-copy. The rule goes
  in invariants U-series.
- **User-fault containment:** faults from ring 3 end the user program and
  return to `enter_user`'s caller; they never panic the kernel. Cover at least
  #PF, #GP, #UD, and #DE, and decide from the saved CS privilege level. Kernel
  faults keep today's panic path, and the double fault stays fatal.
- **User code:** a small hand-written program, assembled into the kernel and
  mapped into the user window. ELF loading is M8.

With no preemption, a user program that never makes a syscall or faults would
stall the kernel. This is accepted for M7 and must be documented.

**Acceptance:** new QEMU cases (for example `user` and `user-negative`):
- **Positive:** embedded user code writes a known line through `int 0x80` and
  exits with a known code. The kernel prints the exit code and then proves
  it's still responsive, for example by running a second program or exiting
  33.
- **Negative:** each is rejected with the expected `AxiomError`, or contained
  as a fault, while the kernel keeps running:
  - `write` with a pointer into kernel memory, an unmapped user pointer, and a
    range that overflows or leaves the window;
  - an oversized length;
  - a stale handle, a wrong-kind handle, and a handle without `WRITE`;
  - an unknown syscall number;
  - a user page fault, a privileged instruction (#GP), and an invalid opcode
    (#UD).
- **Host tests:** the range checks live in a host-testable crate and cover
  overflow and window edges.
- **Invariants:** the U-series and the layout ADR exist.
- **Regressions:** every earlier case, the host tests, and the normal
  shell image stay green.

**Stop before:** ELF loading, multiple processes or address spaces, `fork`,
POSIX, IPC, preemption, `syscall`/`sysret`, or moving the shell to user space.

### M8 — static ELF `hello` (post-0.1)

**Prerequisite:** M7's QEMU cases and host tests pass.

**Build and delivery:**
- **Build:** `crates/user-hello` is a statically linked ring-3 program for a
  bare-metal target, with its own linker script that places it in the user
  window. It uses only the M7 syscall ABI from `abi`. Keep ADR 0001's
  feature-unification setup in mind.
- **Delivery:** as the bootloader ramdisk. `tools/build-image.sh` builds
  `user-hello` first, and `boot-image` passes it to `UefiBoot::set_ramdisk`.
  The kernel reads it through `BootInfo.ramdisk_addr`/`ramdisk_len`. This
  avoids nested cargo builds and `-Z bindeps` (ADR 0001). The ramdisk region
  is bootloader-owned and read-only to the loader, and the invariants must say
  so.

**Loader.** ELF validation (header, program headers, segment bounds, and
flags) lives in a hardware-independent, host-testable crate. The kernel side
maps validated segments and a user stack, then enters through M7's
`enter_user`.
- **Accept:** only `ET_EXEC`, class 64, little-endian, `EM_X86_64`, and
  `PT_LOAD` segments.
- **Reject:**
  - overlapping segments;
  - `filesz > memsz`;
  - offsets or sizes out of bounds, including overflow;
  - segments outside the user window;
  - segments that are both writable and executable;
  - an entry point outside an executable segment.

**Acceptance:**
- A QEMU case shows `hello from user mode` printed through `write`, the exit
  code reported, and the kernel still responsive.
- Host tests reject each malformed input above, plus bad magic, a truncated
  header, and a program header table out of bounds. At least two malformed
  images are also rejected in QEMU without harming the kernel.
- A shell command to run the ramdisk program is optional. If added, the
  `shell` case covers it.

**Stop before:** `fork`, POSIX, dynamic linking, filesystem loading, multiple
processes, IPC, or moving the shell to user space.

---

## Prompt guardrails for future work

Append these to any larger coding request:

```text
Treat the existing repository as authoritative. Make the smallest coherent
change; do not rewrite working boot code or add unrelated dependencies. Keep
the system bootable after the change. State the architectural boundary touched,
list changed files, run the relevant tests, and distinguish verified behavior
from unimplemented future design. Never silently substitute host OS services
for kernel behavior.
```

---

## When to introduce real process isolation

Only after the serial shell, timer, memory mapping, and handle validation are
stable (true since 0.1), introduce the following in this order:

```text
address space object
  -> user/supervisor page permissions
  -> controlled syscall entry
  -> statically linked `hello` ELF loader
  -> one user process and return path
  -> channel IPC with capability transfer
  -> move shell into first user process
```

M7 covers user/supervisor permissions, the syscall entry, and the return path,
using a fixed layout rather than a full address-space object. M8 covers the
ELF loader. A first-class address-space object, per-process handle tables,
and channel IPC come after M8, and each needs its own plan revision.

At that point the prototype becomes meaningfully aligned with the intended
service-based architecture. Before then, calling it a microkernel would be
marketing rather than engineering.

## First-release definition (met)

Axiom 0.1 is complete when a fresh developer can clone it, install documented
prerequisites, run one command, see the serial shell in QEMU, execute all seven
basic commands, and run the complete scripted test suite verifying boot,
exceptions, memory, task progress, shell interaction, and handle validation.

This was met at `a9415ac`, with the readiness check recorded in
`docs/status.md`. Tagging that commit (for example `v0.1.0`) is left to the
maintainer. The next release boundary (0.2) is not defined yet. The proposal
is "M7 + M8: a user program loads, runs, and is contained", to be confirmed
when M8 is planned in detail.
