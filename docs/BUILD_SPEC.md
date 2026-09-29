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

Target: `x86_64`, UEFI boot, QEMU, serial console.  Defer GUI, networking,
disk filesystems, USB, SMP, POSIX, and hardware-driver breadth.

---

## Design decisions

| Area | Prototype decision | Why |
|---|---|---|
| Language | Rust nightly, narrowly scoped `unsafe` | Makes low-level work possible while containing memory-unsafety |
| Boot | UEFI, `bootloader` crate, QEMU/OVMF | Faster initial development than writing an in-house boot protocol |
| Platform | x86_64 only | Avoids multi-architecture work before core invariants exist |
| Console | UART/serial as primary; optional framebuffer later | Reliable under QEMU and easy to test/capture |
| Execution | Kernel-resident cooperative tasks initially | Gets an interactive shell working before user-mode/ELF complexity |
| Kernel shape | Small, modular monolithic prototype evolving toward service isolation | A practical bootstrap path; do not pretend it is a microkernel on day one |
| Memory | Bump allocator first; frame allocator + paging second | Establishes bootability before sophisticated allocation |
| Interface | Internal typed handles and explicit error values | Preserves the eventual object/capability direction |

### Non-negotiable rules

1. The system must keep booting after every completed milestone.
2. Every low-level `unsafe` block needs a nearby safety comment.
3. No user-space pointers or raw integer IDs become trusted authority.
4. Keep architecture-specific code below a narrow `arch/x86_64` boundary.
5. Use versioned traits/protocol types at service boundaries; do not couple modules through private structures.
6. Optimize only after a reproducible benchmark exists.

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

```text
axiom/
├── Cargo.toml                 # workspace only
├── rust-toolchain.toml        # pinned nightly and components
├── .cargo/config.toml         # target and runner configuration
├── crates/
│   ├── kernel/                # no_std kernel entry point
│   │   └── src/
│   │       ├── main.rs
│   │       ├── arch/x86_64/
│   │       ├── boot.rs
│   │       ├── console.rs
│   │       ├── interrupts.rs
│   │       ├── memory.rs
│   │       ├── objects.rs
│   │       ├── task.rs
│   │       └── shell.rs
│   ├── abi/                   # stable, no_std shared types only
│   ├── protocol/              # future IPC request/response schemas
│   └── test-support/          # host-side parsing/unit-test helpers
├── tools/
│   ├── run-qemu.sh
│   └── test-serial.sh
├── docs/
│   ├── ARCHITECTURE.md
│   ├── BUILD_SPEC.md
│   ├── invariants.md
│   ├── status.md              # milestone ledger maintained by coding agents
│   └── adr/
└── README.md
```

Keep `abi` deliberately boring: handle values, rights bitflags, errors, and
wire-safe request types.  It must not import kernel implementation modules.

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

**Initial state:** M0–M7 are planned and not complete. `docs/status.md` becomes
the source of current state once work begins. This table is a planning horizon,
not a permanent roadmap.

| Milestone | Build | Visible proof | Explicitly defer |
|---|---|---|---|
| M0 | Workspace, toolchain, image builder, QEMU runner | One documented command builds and starts QEMU | Kernel features |
| M1 | UEFI entry, serial output, controlled QEMU exit | Script observes `Axiom: booted` | Input and allocation |
| M2 | Exceptions, IDT, panic path | Intentional breakpoint returns; panic test reports success | IRQ devices and recovery |
| M3 | Memory-map parsing, frame allocator, small heap | Frame and allocation tests pass in QEMU | Swapping and reclamation |
| M4 | Timer IRQ and cooperative executor | Two tasks make progress; uptime advances | Preemption and SMP |
| M5 | Serial input, line editor, command shell | Script executes `help` and `echo hello` | Files and external programs |
| M6 | Typed object and handle table | Rights/stale-handle tests pass; `objects` works | Delegation and IPC |
| M7 | Ring 3, syscall path, static ELF `hello` | User program prints and exits without kernel failure | POSIX and dynamic linking |

Under the current plan, M0–M6 define Axiom 0.1 and M7 is the first post-0.1
architecture milestone. This boundary may change when the plan is revised, but
M7 must not begin unless its then-current prerequisites are verified.

---

## First code architecture

### Console contract

```rust
pub trait Console {
    fn write_str(&mut self, text: &str);
    fn try_read_byte(&mut self) -> Option<u8>;
}
```

Start with serial UART.  Wrap it behind a lock only after interrupts or
multiple tasks can write concurrently.  Shell input must handle backspace,
Enter, empty lines, and a fixed maximum line length without allocation.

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

Use a small structured error enum across module boundaries:

```rust
pub enum AxiomError { InvalidHandle, AccessDenied, OutOfMemory, Busy, InvalidArgument }
```

Avoid `unwrap()` in kernel paths except in tests that intentionally halt.

---

## Boot and run loop

```text
UEFI firmware
  -> bootloader loads kernel
  -> kernel configures serial + IDT + memory
  -> kernel prints banner
  -> kernel starts timer and task executor
  -> ShellTask reads a line
  -> command dispatches to an in-kernel service
  -> result prints to serial
```

Initial commands:

| Command | Behavior |
|---|---|
| `help` | List supported commands |
| `echo <text>` | Print text |
| `clear` | Emit ANSI clear sequence |
| `mem` | Report discovered/allocated memory statistics |
| `uptime` | Report timer ticks and elapsed time |
| `objects` | Show debug view of object/handle table |
| `reboot` | Exit QEMU initially; real reset later |

The shell must be a command dispatcher, not a pile of `if` statements in the
kernel entry point.  Use a `Command` trait or static command table.

---

## Development environment

Install only what the current milestone requires.  A reasonable initial set:

```text
Rust nightly + rust-src + llvm-tools-preview
cargo bootimage (or current bootloader image workflow)
QEMU system x86_64
OVMF firmware
```

Use a pinned `rust-toolchain.toml`.  Record exact tool versions in the README.
The run command must direct serial output to the host terminal and disable
graphics unless debugging framebuffer work.

Suggested checks:

```text
cargo fmt --check
cargo clippy --workspace --all-targets
cargo test -p test-support
tools/run-qemu.sh
tools/test-serial.sh   # assert banner and shell command output
```

---

## Milestone instructions

Each subsection is the complete scope for one agent run. The short invocation
under “How to use this document” is sufficient; the agent reads the relevant
subsection here.

### M0 — reproducible project scaffold

**Prerequisite:** Empty or newly initialized repository.

Build the Cargo workspace, pin the Rust nightly toolchain and required
components, select a maintained UEFI-compatible boot/image workflow, and add a
headless QEMU runner. Create the directory skeleton only where current code
needs it. Document exact host prerequisites and one build/run command. Create
`docs/status.md` and record exact versions chosen.

**Acceptance:** Formatting and workspace metadata checks pass; the image build
completes; QEMU can be launched by the documented command. A kernel banner is
not required yet.

**Stop before:** Serial driver, allocator, interrupts, shell, or user mode.

### M1 — serial boot proof

**Prerequisite:** M0 is verified.

Implement the UEFI x86_64 kernel entry point and the smallest COM1 serial
writer. Print `Axiom: booted`, then reach a safe halt loop. Add a test-mode
QEMU exit device so automation can terminate deterministically. Add
`tools/test-serial.sh` (or a portable equivalent) that fails on timeout,
nonzero QEMU status, or missing banner.

**Acceptance:** The serial test captures exactly one boot banner and exits
without manual input. Normal run mode may remain halted for inspection.

**Stop before:** Serial input, heap allocation, IDT, timer, or shell.

### M2 — exception and panic foundation

**Prerequisite:** M1 serial test passes unchanged.

Create the GDT/TSS only if required by the selected interrupt design, install
an IDT, and add handlers for breakpoint, page fault, and double fault. The
panic handler must print useful diagnostics without heap allocation and then
exit QEMU in test mode or halt in normal mode. Keep handlers minimal. Add a
QEMU test for an intentional breakpoint and a separately selected panic test;
normal boot must not deliberately panic.

**Acceptance:** Normal boot still passes M1; breakpoint returns safely; the
panic path prints a recognizable message and terminates deterministically.

**Stop before:** Hardware IRQs, timer scheduling, heap, or input.

### M3 — memory foundation

**Prerequisite:** M2 tests pass.

Parse the bootloader memory map into a physical-frame allocator that excludes
reserved regions. Establish the kernel's paging abstraction without remapping
unrelated memory. Add a small heap using a simple allocator appropriate for a
prototype. Define and document invariants for frame ownership, mapping
lifetimes, and allocator initialization. Ensure allocation failure returns an
error or enters a documented fatal path; never invoke undefined behavior.

**Acceptance:** QEMU tests allocate/free representative values, allocate
enough objects to cross multiple frames, and verify that reserved frames are
never handed out. The boot and exception tests remain green. The `mem` data
source exists, even though the shell does not yet expose it.

**Stop before:** Swapping, demand paging, NUMA, general user mappings, or a
sophisticated production allocator.

### M4 — timer and cooperative execution

**Prerequisite:** M3 tests pass.

Configure one QEMU-supported timer source and its interrupt routing. The ISR
may acknowledge the interrupt and update atomics or enqueue a wake event; it
must not allocate, print, or run arbitrary task code. Implement a small
cooperative executor with a fixed or bounded task set. Run two deterministic
test tasks and maintain monotonic tick/uptime state.

**Acceptance:** A QEMU test proves timer ticks increase and both tasks make
progress without starving each other. All earlier tests remain green.

**Stop before:** Preemption, priorities, SMP, async ecosystem integration, or
user threads.

### M5 — interactive serial shell

**Prerequisite:** M4 tests pass.

Add interrupt-driven or safely polled serial input, a bounded line editor, and
a shell task. Support printable ASCII, backspace, Enter, empty lines, excess
input without buffer corruption, and repeated commands. Use a static command
registry or a small command trait. Implement `help`, `echo`, `clear`, `mem`,
`uptime`, and `reboot`. `reboot` may use the QEMU exit device in the prototype.

**Acceptance:** An automated session observes `axiom>`, sends `help` and
`echo hello`, verifies their output, exercises backspace and an overlong line,
and exits cleanly. No command logic lives in the kernel entry point.

**Stop before:** Filesystem, keyboard driver, pipelines, scripting language,
external executables, or user mode.

### M6 — typed objects and handles

**Prerequisite:** M5 shell test passes.

Implement opaque `Handle` values, `ObjectKind`, rights flags, generations, and
a bounded handle table returning `AxiomError`. A handle is an index/generation
token, never a pointer. Validate slot, generation, type, and rights on every
lookup. Implement close and restricted duplicate operations. Expose only a
debug `objects` shell command with non-sensitive table statistics.

**Acceptance:** Host-side or freestanding tests cover valid lookup, invalid
slot, stale generation after reuse, incorrect kind, denied rights, close, and
rights reduction. The complete serial-shell test remains green.

**Stop before:** Capability transfer, revocation trees, channels, process
tables, or claiming formal capability security.

### M7 — first user-mode program (post-0.1)

**Prerequisite:** M0–M6 are verified together by one clean test run and the
memory invariants have been reviewed.

Introduce user/supervisor page permissions, a minimal ring-3 execution
context, a controlled syscall entry/return path, and a loader for one statically
linked ELF program built in the workspace. The only required syscalls are
`write` to a delegated console capability and `exit`. The user program prints
`hello from user mode` and exits; malformed ELF input and invalid user pointers
must fail without kernel memory access or kernel panic.

**Acceptance:** A QEMU test proves the user program runs, prints through the
syscall path, exits, and leaves the kernel responsive. Negative tests reject
an invalid pointer and malformed executable.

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
