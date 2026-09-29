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

Build a small, bootable Rust operating-system prototype that starts in QEMU,
prints diagnostics, exposes an interactive serial shell, and runs a few tiny
user-facing commands.  It is **not** yet the complete capability-based
microkernel described in the architectural exploration.  It is the smallest
vertical slice that proves the foundation and leaves clean seams for that
future system.

The current Axiom 0.1 planning target should boot to:

```text
Axiom 0.1
axiom> help
help  echo  clear  mem  uptime  objects  reboot
axiom> echo hello
hello
axiom>
```

Everything above except `objects` works today (M5). `Axiom 0.1` is the
user-facing banner printed before the first prompt. The machine-checked boot
marker stays `Axiom: booted`, and the `boot` test case keeps asserting that it
appears exactly once.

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
| Testing | One QEMU image per case, selected by a `test-*` feature; `isa-debug-exit` 33/35; the interactive shell is driven over a pipe | Deterministic, scriptable pass/fail | ADR 0002, 0003, 0006 |
| Kernel shape | Small, modular monolithic prototype evolving toward service isolation | A practical bootstrap path; do not pretend it is a microkernel on day one | ARCHITECTURE.md |
| Interface | Internal typed handles and explicit error values | Preserves the eventual object/capability direction | — |

### Non-negotiable rules

1. The system must keep booting after every completed milestone.
2. Every low-level `unsafe` block needs a nearby safety comment.
3. No user-space pointers or raw integer IDs become trusted authority.
4. Keep architecture-specific code below a narrow `arch/x86_64` boundary.
5. Use versioned traits/protocol types at service boundaries; do not couple modules through private structures.
6. Optimize only after a reproducible benchmark exists.
7. Changes to memory, paging, allocation, interrupt-context, or console rules update `docs/invariants.md` in the same milestone.

---

## High-level shape

```text
                 +-----------------------------+
                 |     Shell and tiny apps      |
                 | help / echo / mem / uptime   |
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

The shell is initially a kernel task.  Later, its command parser can be
retained while its execution moves into a first user process.  This avoids
throwing away the earliest work.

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
│   │       ├── console.rs     # locked COM1 console, exception-safe writer, input
│   │       ├── memory.rs      # frame allocator, heap, stats (+ memory/)
│   │       ├── clock.rs       # tick counter and uptime
│   │       ├── task.rs        # cooperative executor
│   │       ├── shell.rs       # shell task and kernel command table
│   │       ├── qemu_tests.rs  # feature-selected QEMU test cases (+ qemu_tests/)
│   │       └── objects.rs     # planned (M6): kernel objects and handle-table glue
│   ├── boot-image/            # host tool: kernel ELF -> UEFI disk image
│   ├── shell-core/            # no_std, host-tested: console trait, line editor, dispatch
│   ├── abi/                   # planned (M6): stable, no_std shared types only
│   ├── <handle table crate>/  # planned (M6): no_std, host-tested table logic
│   └── protocol/              # planned (post-0.1): IPC request/response schemas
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

Interrupt and timer hardware code lives under `arch/x86_64/`. Arch-neutral
modules (`clock.rs`, `task.rs`) hold only state and logic that non-arch code
consumes.

Keep `abi` deliberately boring: handle values, rights bitflags, errors, and
wire-safe request types.  It must not import kernel implementation modules.

The kernel crate cannot run host tests: it is forced to a bare-metal target
and its binary has `test = false` (ADR 0001). Hardware-independent logic that
deserves unit tests goes in a small `no_std` library crate that also builds
for the host. `shell-core` is the working example: `#![cfg_attr(not(test),
no_std)]`, no dependencies, with the kernel supplying the hardware through a
trait.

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

**Current state:** M0–M5 are complete (see `docs/status.md`). M6–M8 are
planned and not started. This table is a planning horizon, not a permanent
roadmap.

| Milestone | Build | Visible proof | Explicitly defer |
|---|---|---|---|
| M0 ✓ | Workspace, toolchain, image builder, QEMU runner | One documented command builds and starts QEMU | Kernel features |
| M1 ✓ | UEFI entry, serial output, controlled QEMU exit | Script observes `Axiom: booted` | Input and allocation |
| M2 ✓ | Exceptions, IDT, panic path | Intentional breakpoint returns; panic test reports success | IRQ devices and recovery |
| M3 ✓ | Memory-map parsing, frame allocator, small heap | Frame and allocation tests pass in QEMU | Swapping and reclamation |
| M4 ✓ | PIT timer IRQ and cooperative executor | Two tasks make progress; uptime advances | Preemption and SMP |
| M5 ✓ | Serial input, line editor, command shell, interactive test harness | Script executes `help` and `echo hello` | Files and external programs |
| M6 | `abi` crate, typed object and handle table, `objects` | Rights/stale-handle tests pass; `objects` works | Delegation and IPC |
| M7 | Address-space layout, ring 3, syscall path | Embedded user code calls `write`/`exit`; bad pointers are rejected | ELF loading, multiple processes |
| M8 | Static ELF loader for a workspace-built `hello` | User program prints and exits; malformed ELFs are rejected | POSIX and dynamic linking |

Under the current plan, M0–M6 define Axiom 0.1, and M7–M8 are the first
post-0.1 architecture milestones. The former single M7 (ring 3, syscalls, and
ELF loading) was split after M5: each half has enough independent risk to fail
separately. This boundary may change when the plan is revised, but M7 must not
begin unless its then-current prerequisites are verified.

---

## Completed milestones

The original instructions for these milestones are in Git history: M0–M3 in
`git show c46f585:docs/BUILD_SPEC.md`, and M4–M5 in
`git show c66916c:docs/BUILD_SPEC.md`. What they left behind:

| Milestone | Commit | Result | Record |
|---|---|---|---|
| M0 — reproducible scaffold | `3f655f5` | Pinned nightly, workspace, `boot-image`, `tools/run-qemu.sh` | ADR 0001 |
| M1 — serial boot proof | `1fb7770` | COM1 writer, `Axiom: booted`, test-mode QEMU exit, `tools/test-serial.sh` | ADR 0002 |
| M2 — exceptions and panic | `91aafc1` | GDT/TSS with IST, IDT (breakpoint, page fault, double fault), allocation-free panic path, locked console | ADR 0003 |
| M3 — memory foundation | `efc81cc` | Usable-only frame allocator with `Frame` tokens, add-only paging, 256 KiB heap, `memory::stats()` | ADR 0004, `invariants.md` F/P/A |
| M4 — timer and executor | `6145e1f` | PIC/PIT at 100 Hz, atomic-only IRQ handler, `clock`, round-robin executor with a lossless `sti; hlt` idle | ADR 0005, invariants I1–I7 |
| M5 — serial shell | `4c11799` | `shell-core` (editor, dispatch, session; 27 host tests), polled input, six commands, 8042 `reboot`, interactive `shell` case | ADR 0006, invariants C1–C4 |

Checks that must stay green:
- the host unit tests (`cargo test --workspace --exclude kernel`);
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
  purpose once and confirm the test fails before trusting it. Done in M3, M4,
  and M5; record each in `status.md`.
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
  half: the kernel image at `0x100_0000_0000`, its stack at `0x180_0000_0000`,
  the heap at `0x4444_4444_0000`, and the dynamic physical-memory alias. "The
  user half" therefore does not exist yet, and M7 must define it first.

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
- **`TaskContext`:** carries only the tick count. There is no "poll me again
  soon" request yet; add one only when a task demonstrably needs it.

### Objects and handles

```rust
#[repr(transparent)]
pub struct Handle(u32);

pub enum ObjectKind { Task, Channel, MemoryRegion, Console }

bitflags::bitflags! {
    pub struct Rights: u16 { const READ = 1; const WRITE = 2; const ADMIN = 4; }
}
```

For this prototype, a handle table entry is `{ kind, rights, generation,
state }`, where `state` is free/occupied plus a kernel-internal object
reference that never leaves the kernel. Reject invalid slots, stale
generations, mismatched kinds, and missing rights. Treat handles as opaque
values, never pointers.

`bitflags` 2.13.2 is already in the lockfile (through `x86_64`). `abi` may
depend on it with an exact pin, or use a small hand-written newtype; record
the choice.

### Errors

Target shared error enum, introduced in `abi` in M6:

```rust
pub enum AxiomError { InvalidHandle, AccessDenied, OutOfMemory, Busy, InvalidArgument }
```

Subsystems keep their own detailed enums internally (`MemoryError`,
`MapError`, `SpawnError`) and convert at the `abi` boundary. For example,
`OutOfFrames` → `OutOfMemory`, and `SpawnError::Full` → `Busy`. The enum may
grow if M6 decides a kind mismatch needs its own variant (ADR).

Avoid `unwrap()` in kernel paths except in tests that intentionally halt.

---

## Boot and run loop

```text
UEFI firmware
  -> bootloader loads kernel, maps all physical memory
  -> kernel: console -> GDT/TSS/IDT -> memory (frames, paging, heap)   [done]
  -> kernel prints `Axiom: booted` and the memory summary               [done]
  -> kernel starts the PIT timer and enables interrupts                 [done]
  -> executor runs ShellTask, which prints `Axiom 0.1` and prompts      [done]
  -> command dispatches to an in-kernel service                         [done]
  -> result prints to serial                                            [done]
```

Commands:

| Command | Behavior | Data source | Status |
|---|---|---|---|
| `help [command]` | List commands, or describe one | command table | done |
| `echo <text>` | Print text | — | done |
| `clear` | Emit ANSI clear sequence | — | done |
| `mem` | Report discovered/allocated memory statistics | `memory::stats()` | done |
| `uptime` | Report timer ticks and elapsed time | `clock::uptime()` | done |
| `objects` | Show debug view of object/handle table | handle table | M6 |
| `reboot` | Reset via the 8042 (QEMU exits under `-no-reboot`) | — | done |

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

### M6 — typed objects and handles

**Prerequisites:**
- `cargo test --workspace --exclude kernel` passes.
- `tools/test-serial.sh` passes every current case, including `shell`.

**The `abi` crate.** Create `crates/abi` as `no_std` and host-buildable, with
no kernel imports. It holds:
- `Handle(u32)`, an opaque token with a documented index/generation bit split;
- `Rights`;
- `ObjectKind`;
- `AxiomError`.

Kernel error enums convert to `AxiomError` at this boundary.

**Handle table.** Put the table logic in a hardware-independent `no_std`
crate that the kernel uses, following the `shell-core` pattern, so the cases
below are host unit tests. It is a bounded, fixed-capacity table (no heap)
with entries `{ kind, rights, generation, state }`.
- **Lookup:** validates slot, generation, kind, and rights, in that order.
  Decide whether a kind mismatch is `InvalidHandle` or a new variant, and
  record the decision in an ADR.
- **Close:** invalidates the handle and bumps the generation.
- **Duplicate:** returns rights that are a subset of the source. Requesting
  more is `AccessDenied`.
- **Edge cases:** document generation wraparound (for example, retire the slot)
  and table-full behavior (`Busy` or `OutOfMemory`; choose and record).
- **Out of scope:** liveness and revocation (ARCHITECTURE.md §4, step 5) are
  not implemented; state that explicitly.

**Kernel objects.** `objects.rs` registers the kernel objects that actually
exist at boot:
- the console;
- the shell task;
- the heap as a memory region.

`Channel` stays an unused kind until IPC exists. The table and registry are
initialized after memory and before the shell starts. They are never touched
from interrupt context, and `invariants.md` gains handle rules (H-series).

**`objects` command.** Prints one machine-checkable line with only
non-sensitive statistics (capacity, handles in use, and a count per kind),
for example
`objects: 3/64 handles in use (console 1, task 1, memory 1, channel 0)`.
It never prints raw slot indices, generations, or addresses. In the command
table it goes between `uptime` and `reboot`, so `help` prints
`help  echo  clear  mem  uptime  objects  reboot`.

**Acceptance:**
- Host tests cover:
  - valid lookup;
  - invalid slot;
  - stale generation after reuse;
  - wrong kind;
  - denied rights;
  - close, including double close;
  - duplicate with reduced rights;
  - duplicate that tries to escalate rights (rejected);
  - a full table;
  - generation wraparound behavior.
- The `shell` case adds an `objects` step, checks its line, and expects the
  seven-command `help` line.
- Every earlier case stays green.
- An Axiom 0.1 candidate check passes from a fresh clone: `git clone` the
  repository into a temporary directory, then follow `README.md` there
  (`cargo test --workspace --exclude kernel` and `tools/test-serial.sh`).
- `docs/status.md` records the result as the 0.1 readiness check.

**Stop before:** Capability transfer, revocation trees, channels, process
tables, or claiming formal capability security.

### M7 — ring 3 and the syscall path (post-0.1)

**Prerequisites:**
- M0–M6 are verified together by one clean run from a fresh clone.
- `docs/invariants.md` has been reviewed and extended for user mappings before
  any code is written.

**Address-space layout.** Decide this first. Every current kernel mapping is
in the lower canonical half (see the lessons above). Either move the
bootloader's dynamic mappings to the upper half
(`BootloaderConfig::mappings.dynamic_range_start`, and check where the kernel
image itself lands), or reserve an explicit user window that no kernel
mapping can use. Record the layout in an ADR, and make "is this a user
address?" a single checked function.

**Scope.** Add:
- **Descriptor tables:** user code and data segments in the order
  `syscall`/`sysret` requires (in the STAR MSR layout, user data precedes user
  code), and `TSS.RSP0` for ring-3 → ring-0 entries. Timer IRQs can now
  arrive in ring 3. The double-fault IST stack stays.
- **Paging:**
  - user mappings set `USER_ACCESSIBLE` and follow W^X: code is read-execute;
    data and stack are read-write and no-execute;
  - the physical-memory alias, heap, and kernel stay supervisor-only;
  - add invariants for user-mapping ownership and lifetime.
- **Execution context:** a minimal ring-3 context, and a controlled `syscall`
  entry and `sysret` return path.
- **Syscalls:**
  - `write`, to a console handle delegated through the M6 table and checked
    for kind and rights;
  - `exit`.
- **User code:** a small, hand-written code page embedded in the kernel. ELF
  loading is M8.
- **User pointers:**
  - validate that each range lies wholly in the user window, has no overflow,
    and is mapped with `USER` before any access;
  - copy through a checked routine;
  - a fault during a copy must not panic the kernel.

With the cooperative executor and no preemption, a user program runs until it
makes a syscall. A user program that never makes one would stall the kernel.
That is acceptable in M7 and must be documented.

**Acceptance:**
- A QEMU case runs the embedded user code. It writes through the syscall path
  and exits, and the kernel stays responsive afterwards (for example, the
  case finishes with success, or the shell still answers).
- Negative tests reject pointers into kernel mappings, unmapped user
  pointers, overflowing ranges, and a handle with the wrong kind or missing
  rights. The kernel keeps running after each rejection.

**Stop before:** ELF loading, multiple processes, `fork`, POSIX, IPC,
preemption, or moving the shell to user space.

### M8 — static ELF `hello` (post-0.1)

**Prerequisite:** M7's QEMU cases pass.

**Build and load:**
- **Build:** a statically linked user program in the workspace (its own
  bare-metal target configuration and linker script; keep ADR 0001's
  feature-unification setup in mind).
- **Load:** embed its ELF in the kernel (`include_bytes!`) or deliver it as the
  bootloader ramdisk; there is no filesystem.
- **Loader:** validates the header, the program headers, and that every
  segment lies in the user window with W^X permissions. Then it maps the
  segments and a user stack, and enters the program through the M7 path.

**Acceptance:**
- A QEMU case shows the program printing `hello from user mode` through
  `write` and exiting, with the kernel still responsive.
- Negative tests reject malformed executables, and the kernel keeps running:
  - bad magic, wrong class, or wrong machine;
  - a truncated header;
  - a program header table out of bounds;
  - a segment outside the user window or overlapping a kernel mapping;
  - a segment that is both writable and executable.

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
stable, introduce the following in this order:

```text
address space object
  -> user/supervisor page permissions
  -> controlled syscall entry
  -> statically linked `hello` ELF loader
  -> one user process and return path
  -> channel IPC with capability transfer
  -> move shell into first user process
```

M7 covers user/supervisor permissions and the syscall entry, with an address
layout rather than a full address-space object. M8 covers the ELF loader and
the first process return path. A first-class address-space object and channel
IPC come after M8.

At that point the prototype becomes meaningfully aligned with the intended
service-based architecture. Before then, calling it a microkernel would be
marketing rather than engineering.

## Current first-release definition

Axiom 0.1 is complete when a fresh developer can clone it, install documented
prerequisites, run one command, see the serial shell in QEMU, execute all seven
basic commands, and run the complete scripted test suite verifying boot,
exceptions, memory, task progress, shell interaction, and handle validation.
After M5, only `objects` and handle validation (M6) remain. Everything
else—including user mode—is outside the current 0.1 scope. This definition is
expected to be revisited after each accepted milestone.
