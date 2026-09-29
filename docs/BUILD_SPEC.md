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

`Axiom 0.1` is the user-facing banner printed before the first prompt. The
machine-checked boot marker stays `Axiom: booted`, and the `boot` test case
keeps asserting that it appears exactly once.

Target: `x86_64`, UEFI boot, QEMU, serial console.  Defer GUI, networking,
disk filesystems, USB, SMP, POSIX, and hardware-driver breadth.

---

## Design decisions

| Area | Prototype decision | Why | Record |
|---|---|---|---|
| Language | Rust nightly (pinned), narrowly scoped `unsafe` | Makes low-level work possible while containing memory-unsafety | `rust-toolchain.toml` |
| Boot | UEFI via `bootloader` 0.11 and a host `boot-image` tool; QEMU/OVMF | Faster than an in-house boot protocol; every build step stays visible | ADR 0001 |
| Platform | x86_64 only | Avoids multi-architecture work before core invariants exist | — |
| Console | COM1 serial first; framebuffer optional later | Reliable under QEMU and easy to capture | ADR 0003 |
| Exceptions | IDT plus a GDT/TSS whose IST stack serves double faults; fatal exceptions use the panic path | Stack overflow is diagnosable; one fatal reporter | ADR 0003 |
| Memory | Frame allocator + paging over the bootloader's physical-memory mapping; fixed linked-list heap | Real frame ownership from the start; heap with free/reuse | ADR 0004, `invariants.md` |
| Testing | One QEMU image per test case, selected by a `test-*` feature; `isa-debug-exit` status 33/35 | Deterministic, scriptable pass/fail | ADR 0002, ADR 0003 |
| Execution | Kernel-resident cooperative tasks initially | Gets an interactive shell working before user-mode/ELF complexity | — |
| Kernel shape | Small, modular monolithic prototype evolving toward service isolation | A practical bootstrap path; do not pretend it is a microkernel on day one | ARCHITECTURE.md |
| Interface | Internal typed handles and explicit error values | Preserves the eventual object/capability direction | — |

### Non-negotiable rules

1. The system must keep booting after every completed milestone.
2. Every low-level `unsafe` block needs a nearby safety comment.
3. No user-space pointers or raw integer IDs become trusted authority.
4. Keep architecture-specific code below a narrow `arch/x86_64` boundary.
5. Use versioned traits/protocol types at service boundaries; do not couple modules through private structures.
6. Optimize only after a reproducible benchmark exists.
7. Changes to memory, paging, allocation, or interrupt-context rules update `docs/invariants.md` in the same milestone.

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
│   │       ├── arch/x86_64/   # port I/O, serial, GDT/TSS, IDT, paging, QEMU exit
│   │       ├── console.rs     # locked COM1 console and exception-safe writer
│   │       ├── memory.rs      # frame allocator, heap, stats (+ memory/)
│   │       ├── qemu_tests.rs  # feature-selected QEMU test cases (+ qemu_tests/)
│   │       ├── task.rs        # planned (M4)
│   │       ├── clock.rs       # planned (M4)
│   │       ├── shell.rs       # planned (M5)
│   │       └── objects.rs     # planned (M6)
│   ├── boot-image/            # host tool: kernel ELF -> UEFI disk image
│   ├── abi/                   # planned (M6): stable, no_std shared types only
│   ├── protocol/              # planned (post-0.1): IPC request/response schemas
│   └── <logic crates>/        # planned (M5+): hardware-independent, host-testable
├── tools/
│   ├── build-image.sh         # kernel + UEFI image (--release, --test, --test-case)
│   ├── qemu-env.sh            # shared QEMU/OVMF discovery
│   ├── run-qemu.sh            # the documented build-and-run command
│   └── test-serial.sh         # QEMU test-case runner
├── docs/
│   ├── ARCHITECTURE.md
│   ├── BUILD_SPEC.md
│   ├── invariants.md
│   ├── status.md              # milestone ledger maintained by coding agents
│   └── adr/
└── README.md
```

Interrupt and timer hardware code lives under `arch/x86_64/`. Add an
arch-neutral module (for example `clock.rs`) only for state that non-arch code
consumes.

Keep `abi` deliberately boring: handle values, rights bitflags, errors, and
wire-safe request types.  It must not import kernel implementation modules.

The kernel crate cannot run host tests: it is forced to a bare-metal target
and its binary has `test = false` (ADR 0001). Hardware-independent logic that
deserves unit tests (line editing, command parsing, handle tables) goes in
small `no_std` library crates that also build for the host.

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

**Current state:** M0–M3 are complete (see `docs/status.md`). M4–M7 are
planned and not started. This table is a planning horizon, not a permanent
roadmap.

| Milestone | Build | Visible proof | Explicitly defer |
|---|---|---|---|
| M0 ✓ | Workspace, toolchain, image builder, QEMU runner | One documented command builds and starts QEMU | Kernel features |
| M1 ✓ | UEFI entry, serial output, controlled QEMU exit | Script observes `Axiom: booted` | Input and allocation |
| M2 ✓ | Exceptions, IDT, panic path | Intentional breakpoint returns; panic test reports success | IRQ devices and recovery |
| M3 ✓ | Memory-map parsing, frame allocator, small heap | Frame and allocation tests pass in QEMU | Swapping and reclamation |
| M4 | PIT timer IRQ and cooperative executor | Two tasks make progress; uptime advances | Preemption and SMP |
| M5 | Serial input, line editor, command shell, interactive test harness | Script executes `help` and `echo hello` | Files and external programs |
| M6 | `abi` crate, typed object and handle table | Rights/stale-handle tests pass; `objects` works | Delegation and IPC |
| M7 | Ring 3, syscall path, static ELF `hello` | User program prints and exits without kernel failure | POSIX and dynamic linking |

Under the current plan, M0–M6 define Axiom 0.1 and M7 is the first post-0.1
architecture milestone. This boundary may change when the plan is revised, but
M7 must not begin unless its then-current prerequisites are verified.

---

## Completed milestones

The original instructions for these milestones are in Git history
(`git show c46f585:docs/BUILD_SPEC.md`). What they left behind:

| Milestone | Commit | Result | Record |
|---|---|---|---|
| M0 — reproducible scaffold | `3f655f5` | Pinned nightly, workspace, `boot-image`, `tools/run-qemu.sh` | ADR 0001 |
| M1 — serial boot proof | `1fb7770` | COM1 writer, `Axiom: booted`, test-mode QEMU exit, `tools/test-serial.sh` | ADR 0002 |
| M2 — exceptions and panic | `91aafc1` | GDT/TSS with IST, IDT (breakpoint, page fault, double fault), allocation-free panic path, locked console | ADR 0003 |
| M3 — memory foundation | `efc81cc` | Usable-only frame allocator with `Frame` tokens, add-only paging, 256 KiB heap, `memory::stats()` | ADR 0004, `invariants.md` |

QEMU test cases that must stay green: `boot`, `breakpoint`, `panic`,
`page-fault`, `double-fault`, `memory`, `heap-oom`.

### Lessons carried forward

- **QEMU exit statuses:** `isa-debug-exit` cannot produce status 0. Test success
  is 33, and the panic path's failure is 35. The exit device is compiled only
  into test images (ADR 0002).
- **Shared crates:** a dependency shared by the kernel and host crates can leak
  host-only features (such as `std`) into the kernel. Per-package feature
  unification in `.cargo/config.toml` handles this; keep it when adding
  dependencies.
- **Host scripts:** tools must run under macOS bash 3.2. That means no
  `timeout(1)`, no associative arrays, and guarded empty-array expansion under
  `set -u`.
- **Mutation checks:** for invariant-checking tests, break the invariant on
  purpose once and confirm the test fails before trusting it (done in M3).
- **Clean builds:** verify from a clean `cargo clean` build, because a cached
  build can hide feature-unification or dependency problems.

---

## First code architecture

### Console contract

```rust
pub trait Console {
    fn write_str(&mut self, text: &str);
    fn try_read_byte(&mut self) -> Option<u8>;
}
```

Output is implemented: a spin-locked global COM1 console (`console.rs`), plus
`force_write_fmt` for exception and panic paths, which never waits for the
lock (ADR 0003). Input (`try_read_byte`) arrives in M5. Shell input must handle
backspace, Enter, empty lines, and a fixed maximum line length without
allocation.

### Tasks

```rust
pub trait Task {
    /// Returns true only when the task is permanently complete.
    fn poll(&mut self, cx: &mut TaskContext) -> bool;
}
```

Use a fixed-capacity task list at first. `ShellTask` polls input; `ClockTask`
updates uptime.  Timer interrupts only set a tick flag; avoid doing complex
work in interrupt context.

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
state }`.  Reject invalid slots, stale generations, mismatched kinds, and
missing rights.  Treat handles as opaque values, never pointers.

### Errors

Target shared error enum, introduced in `abi` in M6:

```rust
pub enum AxiomError { InvalidHandle, AccessDenied, OutOfMemory, Busy, InvalidArgument }
```

Until then, subsystems return their own structured enums (`MemoryError`,
`MapError`). From M6 on, they convert to `AxiomError` at the `abi` boundary
(for example, `OutOfFrames` → `OutOfMemory`) and keep their detailed enums
internally.

Avoid `unwrap()` in kernel paths except in tests that intentionally halt.

---

## Boot and run loop

```text
UEFI firmware
  -> bootloader loads kernel, maps all physical memory
  -> kernel: console -> GDT/TSS/IDT -> memory (frames, paging, heap)   [done]
  -> kernel prints `Axiom: booted` and the memory summary               [done]
  -> kernel starts timer and task executor                              [M4]
  -> ShellTask prints `Axiom 0.1`, reads a line                         [M5]
  -> command dispatches to an in-kernel service
  -> result prints to serial
```

Initial commands:

| Command | Behavior | Data source |
|---|---|---|
| `help` | List supported commands | command table |
| `echo <text>` | Print text | — |
| `clear` | Emit ANSI clear sequence | — |
| `mem` | Report discovered/allocated memory statistics | `memory::stats()` (M3) |
| `uptime` | Report timer ticks and elapsed time | clock (M4) |
| `objects` | Show debug view of object/handle table | handle table (M6) |
| `reboot` | Reset the machine (QEMU exits under `-no-reboot`) | — |

The shell must be a command dispatcher, not a pile of `if` statements in the
kernel entry point.  Use a `Command` trait or static command table.

---

## Development environment

Documented in `README.md` with exact versions:

```text
rustup, which installs the pinned nightly from rust-toolchain.toml
  (rust-src, llvm-tools-preview, rustfmt, clippy, x86_64-unknown-none)
QEMU (qemu-system-x86_64) with x86_64 edk2/OVMF firmware
bash 3.2 or newer
```

The run command directs serial output to the host terminal and disables
graphics.

Required checks before declaring a milestone complete:

```text
cargo fmt --all --check
cargo clippy --workspace --all-targets -- -D warnings
cargo clippy --workspace --all-targets --features kernel/<f> -- -D warnings   # every test-* feature
cargo test --workspace --exclude kernel      # once host-testable crates exist (M5+)
tools/build-image.sh --release
tools/test-serial.sh                         # every QEMU case
tools/run-qemu.sh                            # normal boot, checked by hand for panics
```

### Adding a QEMU test case

1. Add a `test-<name> = ["qemu-test"]` kernel feature and count it in the
   at-most-one check in `qemu_tests.rs`.
2. Implement the case in `qemu_tests.rs` (or `qemu_tests/<name>.rs`). Success
   ends in `ExitCode::Success` (33); expected fatal behavior ends in the panic
   path (35).
3. Add the case to `tools/test-serial.sh`, with its expected status and exact
   line patterns, and to the README table.
4. Assert on counts and exact lines, never on wall-clock time. QEMU's TCG
   clock does not run in real time.

---

## Milestone instructions

Each subsection is the complete scope for one agent run. The short invocation
under “How to use this document” is sufficient; the agent reads the relevant
subsection here.

### M4 — timer and cooperative execution

**Prerequisite:** `tools/test-serial.sh` passes every current case.

**Timer source.** Use the legacy 8259 PIC pair with the PIT:
- Remap the PICs to vectors 32–47 and mask every line except IRQ 0.
- Program the PIT at a documented rate (100 Hz is suggested).

This needs only port I/O, so paging stays unchanged. First confirm that
IRQ 0 is actually delivered after `ExitBootServices` under OVMF. If it is not,
stop and revise the plan. The alternative, a LAPIC timer, needs an MMIO
mapping API that the paging layer does not have yet (it maps only owned RAM
frames; invariants F4 and P3).

**Interrupt handler.** The IRQ 0 handler:
- increments an atomic tick counter;
- optionally sets a wake flag;
- sends EOI.

It must not allocate, print, take the console, `MEMORY`, or heap locks, or
run task code (invariant A5). Handle spurious IRQ 7/15 correctly.

**Enabling interrupts.** Interrupts are now enabled in normal execution.
- **Fatal path:** keeps `cli; hlt`.
- **Executor idle:** uses an atomic `sti; hlt` sequence, so a tick cannot be
  lost between checking for work and halting.
- **Shared state:** state shared with the handler is atomic. If a lock is ever
  shared with an interrupt handler, it must be taken with interrupts disabled.
- **Invariants:** record these rules in `docs/invariants.md`.

**Executor.**
- **Scheduling:** a fixed-capacity, round-robin cooperative executor over the
  `Task` trait. A task that returns `true` is retired.
- **Clock:** a monotonic tick and uptime data source that the future `uptime`
  command will use.
- **Normal boot:** starts the executor and idles with interrupts enabled; it
  has no demo tasks.

**Acceptance:**
- A new QEMU case (for example `timer`) runs two deterministic tasks. Each
  counts its polls and yields. The case stops once the tick count reaches a
  threshold (for example, 10 ticks).
- The case asserts that:
  - ticks strictly increased;
  - uptime never decreased across reads;
  - both tasks made progress;
  - neither task starved: under round-robin, their poll counts differ by at
    most one.
- It prints one summary line, which the runner checks.
- Every earlier case stays green.
- Normal boot still prints the banner and memory line, does not panic, and
  idles.
- An ADR records the timer choice, and `invariants.md` gains the
  interrupt-context rules.

**Stop before:** Preemption, priorities, SMP, APIC/HPET, async ecosystem
integration, or user threads.

### M5 — interactive serial shell

**Prerequisite:** `tools/test-serial.sh` passes every current case, including
the M4 timer case.

**Input.** Implement `try_read_byte` in one of two ways:
- poll COM1's data-ready bit from the shell task (the simplest option with a
  cooperative executor);
- use the COM1 IRQ, with its handler filling a fixed-size ring buffer (no
  allocation).

**Line editor.** A fixed buffer (128 bytes is suggested) with these rules:
- **Printable ASCII:** echoed.
- **Backspace:** `0x08` or `0x7F` erases with `\b \b`.
- **Enter:** `\r` or `\n` ends a line, and `\r\n` counts as one Enter.
- **Other control bytes:** ignored.
- **Overflow:** input past the buffer is dropped without corrupting it. On
  Enter, the line is reported as too long and not executed.

Put the line editor and command parser in a hardware-independent `no_std`
library crate, and unit-test the edge cases on the host.

**Commands.** Use a static command table of name, help text, and handler.
- **Set:** `help`, `echo`, `clear`, `mem` (from `memory::stats()`), `uptime`
  (from the M4 clock), and `reboot`.
- **Banner:** print `Axiom 0.1` before the first prompt; `Axiom: booted`
  remains the boot marker.
- **`reboot`:** the exit device is test-only (ADR 0002), so `reboot` resets the
  machine instead: pulse the 8042 reset line (port `0x64` ← `0xFE`), with a
  deliberate triple fault as fallback. The runners use `-no-reboot`, so QEMU
  then exits with status 0. Using the exit device instead requires revising
  ADR 0002.

**Test harness.** `tools/test-serial.sh` currently only captures output
(`-serial file:`, stdin from `/dev/null`). Add a bidirectional mode with no new
host dependencies, for example QEMU `-serial pipe:` FIFOs driven from bash.
Wait for each `axiom> ` prompt before sending the next line, apply a timeout to
every step, and keep the full transcript as the case's log.

**Acceptance:**
- A `shell` case:
  - sees `Axiom 0.1` and `axiom> `;
  - `help` lists exactly the six M5 commands;
  - `echo hello` prints `hello`;
  - a line corrected with backspace runs as corrected;
  - an empty line re-prompts;
  - an overlong line produces the documented error, and the next command
    still works;
  - `mem` and `uptime` print their data;
  - `reboot` ends QEMU with status 0 within the timeout.
- Host unit tests for the line editor and parser pass.
- No command logic lives in the kernel entry point.
- Every earlier case stays green.

**Stop before:** Filesystem, keyboard driver, pipelines, scripting language,
external executables, or user mode.

### M6 — typed objects and handles

**Prerequisite:** `tools/test-serial.sh` passes every current case, including
`shell`.

**The `abi` crate.** Create `crates/abi` as `no_std` and host-buildable, with
no kernel imports. It holds:
- `Handle(u32)`, an opaque token with a documented index/generation bit split;
- `Rights` (bitflags);
- `ObjectKind`;
- `AxiomError`.

Kernel error enums convert to `AxiomError` at this boundary.

**Handle table.** A bounded, fixed-capacity table with entries
`{ kind, rights, generation, state }`.
- **Lookup:** validates slot, generation, kind, and rights, in that order.
  Decide whether a kind mismatch is `InvalidHandle` or a new variant, and
  record the decision in an ADR.
- **Close:** invalidates the handle and bumps the generation.
- **Duplicate:** returns rights that are a subset of the source. Requesting
  more is `AccessDenied`.
- **Edge cases:** document generation wraparound (for example, retire the slot)
  and table-full behavior.
- **Out of scope:** liveness and revocation (ARCHITECTURE.md §4, step 5) are
  not implemented; state that explicitly.

**`objects` command.** A debug command that prints only non-sensitive
statistics: capacity, handles in use, and counts per kind.

**Acceptance:**
- Host tests (preferred) or QEMU tests cover:
  - valid lookup;
  - invalid slot;
  - stale generation after reuse;
  - wrong kind;
  - denied rights;
  - close;
  - duplicate with reduced rights;
  - duplicate that tries to escalate rights (rejected);
  - a full table.
- The `shell` case adds `objects`, and `help` lists all seven commands.
- A run of the README's instructions from a fresh clone passes the whole
  suite. That run is the Axiom 0.1 candidate check.

**Stop before:** Capability transfer, revocation trees, channels, process
tables, or claiming formal capability security.

### M7 — first user-mode program (post-0.1)

**Prerequisites:**
- M0–M6 are verified together by one clean test run from a fresh clone.
- `docs/invariants.md` has been reviewed and extended for user mappings before
  any code is written.

**Scope.** Introduce:
- user/supervisor page permissions;
- a minimal ring-3 execution context;
- a controlled syscall entry and return path;
- a loader for one statically linked ELF program built in the workspace.

The only required syscalls are `write`, to a console capability delegated as
an M6 handle, and `exit`. The user program prints `hello from user mode` and
exits. Malformed ELF input and invalid user pointers must fail without kernel
memory access or a kernel panic.

**Known work items:**
- **GDT and TSS:** add user code and data segments in the order
  `syscall`/`sysret` requires (in the STAR MSR layout, user data precedes user
  code), and set `TSS.RSP0` for ring-3 → ring-0 transitions. The double-fault
  IST stack stays.
- **Paging:**
  - user mappings set `USER_ACCESSIBLE` and follow W^X: code is read-execute;
    data and stack are read-write and no-execute;
  - the physical-memory alias and the heap stay supervisor-only;
  - add invariants for user-mapping ownership and lifetime.
- **Loading:**
  - there is no filesystem, so embed the ELF in the kernel (`include_bytes!`)
    or use the bootloader's ramdisk;
  - the user crate builds for a bare-metal target with its own linker script;
  - keep the feature-unification setup (ADR 0001) in mind.
- **User pointers:**
  - validate that each range lies wholly in the user half, has no overflow,
    and is mapped with `USER` before any access;
  - copy through a checked routine;
  - a fault during a copy must not panic the kernel.

**Acceptance:**
- A QEMU test proves that the user program runs, prints through the syscall
  path, exits, and leaves the kernel responsive.
- Negative tests reject:
  - pointers to kernel addresses, to unmapped memory, and ranges that
    overflow;
  - malformed executables: bad magic, a truncated header, a segment outside
    the user range.
- The kernel keeps running after each rejection.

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

At that point the prototype becomes meaningfully aligned with the intended
service-based architecture. Before then, calling it a microkernel would be
marketing rather than engineering.

## Current first-release definition

Axiom 0.1 is complete when a fresh developer can clone it, install documented
prerequisites, run one command, see the serial shell in QEMU, execute all seven
basic commands, and run the complete scripted test suite verifying boot,
exceptions, memory, task progress, shell interaction, and handle validation.
Everything else—including user mode—is outside the current 0.1 scope. This
definition is expected to be revisited after each accepted milestone.
