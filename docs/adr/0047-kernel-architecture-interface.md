# ADR 0047: Kernel architecture interface

- Status: accepted
- Date: 2026-12-28

## Decision

Document the internal contract in `kernel/src/arch/mod.rs`, including the
points where a backend calls common code. Select one implementation with
`cfg(target_arch)`. A target without one fails to build with that message. The first implementation is x86-64.
A build checks the exports and their callers for the selected target.
A trait with associated types would introduce type aliases or generic
callers for a choice the target already makes. Each implementation needs
its own build and guest tests in either design.

The kernel owns scheduling, frame ownership, address-space policy, syscall
validation, handles, rights, errors, message encodings, and checked size
arithmetic. The architecture supplies machine operations and keeps its
registers, page-table entries, and exception encodings private. The present
x86-64 ABI, ELF validation rules, and serial test output keep their values.

The x86-64 backend reports user faults with the vector and error code and
saves general registers for fault ports. Paging supplies the access and cause.
The backend applies a checked register answer when the faulting thread
resumes. See [ADR 0050](0050-exceptions-and-foreign-execution.md#reports).

## Contract

Machine entries use bounded work, allocate nothing, and take no lock an
interrupted thread could hold. Maskable IRQ handlers acknowledge hardware
before a possible switch. Only a timer IRQ from user mode can enter the
scheduler. A contained user fault can also mark its thread finished. Both
paths release the scheduler lock before switching. Boot code uses
single-entry initialization. Thread context and syscall handlers may use
normal locks in kernel lock order and release them before a wait or switch.

| Area | Operations, callers, and guarantees | ARM64 considerations |
| --- | --- | --- |
| CPU bring-up | Boot initializes privileged execution, exception entry, and register-state policy once, before the heap. It leaves maskable interrupts off. Early setup uses static storage and takes no lock that an entry path can wait on. | Exception vectors and exception levels replace descriptor and interrupt tables. Each build matches its compiler and user vector-state policy to what the switch saves. |
| Interrupt control | Boot, the scheduler, and the executor can mask or unmask local IRQs. Standalone operations set the state and do not nest as a save-and-restore pair. The scheduler or executor enters idle with IRQs masked, conditions checked, and no lock held. Enable-and-wait preserves a pending wake. The terminal halt keeps IRQs masked. These IRQ-state operations allocate nothing and take no locks. Controller takeover runs in boot context and uses checked firmware copies after the heap is ready. | Use local IRQ masking and an idle sequence that preserves the same pending wake guarantee. |
| Message interrupts | Once interrupt startup finishes, device code can reserve a vector until reboot. It gets an opaque binding with the address and data to program and a count of deliveries. The IRQ increments that count, wakes the executor, and sends EOI. Device code owns configuration and masking. | The initial ARM64 image has no message interrupt binding. |
| Timer | Boot starts interrupts after exception and scheduler setup. The x86-64 adapter uses the ACPI root to take over the controllers and calibrate the local timer. The first success enables normal IRQ delivery. A repeated start has no effect. The architecture supplies the logical tick frequency. The IRQ reports a tick and a wake, charges user time when applicable, and acknowledges before any preemption. No heap or ordinary locks. | A generic timer and a platform interrupt controller can supply the tick. Counter frequency and interrupt wiring belong to the implementation. |
| User entry and traps | The scheduler prepares a stopped thread on its own guarded kernel stack from an entry PC, aligned user stack, and ordered argument values. It switches only between live contexts with IRQs masked and locks released. The implementation saves the required context and selects the incoming kernel entry stack before user execution. Syscall entry hands common code a number and ordered arguments and writes back the status and value. Syscall code may be interrupted by IRQs and may block in thread context. A copy between kernel and user memory runs in thread context, on a range that common code has validated in the running address space. Exception entry itself never allocates or waits. | EL0/EL1 stacks, saved PC and status, exception syndrome, and fault-address validity differ. The backend handles argument registers, return instructions, TLS, and vector state. |
| Address spaces and paging | Memory initializes the active kernel mapping once, creates and destroys user spaces, maps initialized RAM or device pages, and queries access and translations. The memory subsystem owns serialization and supplies physical frames for table updates. The scheduler activates only a known live root, with IRQs masked and no lock held. Activation and bounded queries need no allocation. Reclaim only after users are stopped and old translations are invalid. The backend chooses page geometry, canonical ranges, kernel mapping layout, and the address-to-pointer operation for already validated kernel mappings. Current mappings stay add-only until teardown. The backend keeps 4 GiB from the start of the managed kernel window free for the heap, kernel stacks, device registers, and DMA memory. | The backend can use separate user and kernel translation roots, different granules and device attributes, and explicit TLB ordering. Current callers still require the existing 4 KiB page agreement. |
| Console and platform devices | The console initializes the serial port during boot, serializes ordinary writes in thread context, and bounds receive work in the IRQ. Emergency output takes no blocking lock and may interleave. Serial access allocates nothing. The device registry serializes PCI configuration access under its own lock after the timer starts. The backend reads the firmware tables once, when interrupts start, and reports the memory of configuration space and the interrupt controllers and the ports of the firmware. It says so if a table cannot be used. A constant says whether devices see the CPU's caches. The wall clock takes a bounded RTC sample in boot or the clock case, then common code advances it by ticks. These machine operations allocate nothing and do not run in IRQ or fault context, apart from console receive and emergency output. | UART, PCI configuration transport, and RTC sources are platform choices. A platform may have no PCI or wall clock. |
| Entropy | Device code probes for a source during boot. A thread or syscall can request a word. The backend supplies one attempt and the attempt budget. Device code counts attempts and preserves unavailable and exhausted results. A machine attempt allocates nothing and takes no blocking lock. | The platform can supply a different source, diagnostic name, or attempt budget, or report unavailable. |
| Power | The shell can request reboot. The architecture masks IRQs, issues a bounded reset request, and uses a terminal path if execution continues. It allocates nothing and takes no locks. | The platform supplies the reset operation, such as a firmware call. |
| Test support | Feature-gated helpers provide guest exit, controlled traps, device fixtures, and embedded user programs behind neutral test entry points. Test callers arrange fixtures in thread context. The architecture owns their sequences and exact machine assertions. The trap and exit mechanisms inherit the same IRQ, allocation, and lock rules. | The platform supplies its emulator exit and fixtures. Some exception stimuli are specific to x86-64. |

The architecture identifies the trap's privilege of origin and exposes the
trap instruction address and ordered program arguments.
[ADR 0044](0044-kernel-abi-version-and-entry-library.md) defines how the
entry library and program start use them.

Common fault classes describe memory access, protection, invalid
instruction, unavailable execution state, arithmetic, debug, alignment, and
other. ADR 0050 gives them the numbers 1 to 8 in this order.
The adapter records the trap PC and any valid fault address before nested
entry can overwrite machine state. Fault resolution
can also use the attempted memory access and whether translation or
permissions failed, where the architecture reports those facts. The x86-64
adapter keeps the original fault vector, error bits, and diagnostic names
for the current wait ABI and logs. Common code owns the result of a user program and the record that ends it.
Today only guest tests read the class, and user faults end the current
thread. Kernel faults use the fatal path. A deliberate breakpoint can
report and return to its caller. One from user mode is a fault. The paging interface leaves room
for staged mapping changes, instruction-cache maintenance, and copies through the kernel's own
mapping. [ADR 0045](0045-memory-objects-and-user-copy.md) defines those rules.

The original x86-64 emergency transmitter could wait without limit if the
UART stopped. [ADR 0057](0057-framebuffer-emergency-output.md) bounds the
emergency transmitter.

## Boot handoff

Move the loader entry macro and configuration into the x86-64 adapter.
It passes Axiom boot data to the single common boot sequence before memory
initialization. The data holds the memory map view, physical-memory offset,
the optional physical ACPI root address,
and optional read-only archive. Later work adds each field with its first
reader. ADR 0054 defines the separate ARM64 protocol. The initial ARM64 adapter
checks a short handoff header and bypasses the common boot sequence while
the memory map and paging support are absent. The ARM64 memory work
removes this transitional exception.

Use a read-only, kernel-lifetime view of the loader's reserved memory map.
The adapter exposes the original order and extents and yields Axiom region
values on demand. The map must not call memory usable while the kernel
image, a page table, a stack, boot data, or the archive lies in it. The
physical-memory offset must reach all physical memory. Common code relies on
both for memory safety, so every boot adapter has to keep them. Keep usable
RAM, loader-owned reserved RAM, and other reserved ranges distinct. The allocator must still reject frames
overlapping any reservation, and MMIO must still reject ranges overlapping
usable or loader-owned RAM. The memory test probes the original map
backing and checks frame exhaustion without reuse or reservation overlap.
Make the archive a kernel-lifetime byte slice over its existing mapping.
The adapter trusts its loader for the map, the physical-memory mapping, and
the extent of the archive. A missing mapping stops the boot, and a missing
archive leaves the kernel without programs. The adapter keeps all loader
types and unsafe lifetime assumptions local. No heap, lock, map size cap,
layout cast, or second copy of the RAM contents is needed. A fixed scratch
array would introduce a map size limit before the frame allocator exists.
The transitional ARM64 entry only checks the header and exercises early
machine operations. It does not implement a second initialization order
for shared subsystems.

## Target selection

Keep `x86_64-unknown-none` as each freestanding package's Cargo
`default-target`. An explicit Cargo target overrides the default. Host tools
still build for the host in an ordinary mixed workspace invocation. Target
gating for `bootloader_api` and `x86_64` is planned. Pinned Cargo panics
when it resolves those gated dependencies in a mixed workspace build with
either a default or a forced package target. ARM64 boot bring-up reproduced
the resolver panic. Keep resolver 3 and the two dependencies unconditional
until a pinned toolchain includes the Cargo fix.
[Cargo issue 12108](https://github.com/rust-lang/cargo/issues/12108)

The image builder accepts `--target`
and uses one triple for the freestanding compiler and artifact paths.
It runs the packers for the host. Image generation accepts x86-64 until
another boot path exists and refuses unsupported triples before writing
artifacts. A workspace-wide target would also retarget the host tools.
`forced-target` prevents overriding the package default.

On the pinned nightly, changing just `user-hello` to `default-target`
preserved the mixed workspace check and the byte-for-byte macOS release
archive. The Cargo unit graph, build-script target, actual runtime compiler
invocation, and `forced-target` control establish that the explicit target
overrides the default, even though the x86 runtime cannot compile for the
alternate target.
[Cargo's per-package target rules](https://doc.rust-lang.org/nightly/cargo/reference/unstable.html#per-package-target)

## Transitional exceptions

The layout check reads the Rust tokens of `kernel/src/` outside `arch/`. It
refuses assembly macros, target conditions, included files, and
architecture-only names, also when an import spans lines or renames them.
Match exceptions by exact path and symbol. Comments and strings are not
read, so text such as a serial diagnostic can name a machine part. The check
finds mistakes. It cannot stop code that hides a name on purpose.

| Exact use | Reason and removal owner |
| --- | --- |
| `kernel/Cargo.toml` with unconditional `bootloader_api` and `x86_64` | ARM64 boot bring-up reproduced the mixed-workspace resolver panic. Revisit the dependency gate when a pinned toolchain includes the Cargo fix. |
| `kernel/src/main.rs` with target conditions on the interrupt ABI feature, x86-64 modules and test lint, and the two panic-writer imports | Rust requires the interrupt ABI feature at crate level. The ARM64 canary uses the architecture emergency writer before it can run the common boot sequence or tests. The ARM64 memory work owns the transition. |
| `kernel/src/devices/wall_clock.rs` with `arch::cmos::read`, `cmos_rtc::Error`, `cmos_rtc::read_settled`, and `cmos_rtc::decode`, each written as a full path | Keep the existing RTC reader and decoder at the wall-clock sampling point. The clock case calls the same sampling operation. Clock service cutover owns the replacement, and legacy ABI removal deletes this path. |
| `protocols/kernel-abi/src/lib.rs` with `ExitStatus::Faulted(u8)` and its encode, decode, and fixture uses. `kernel/src/tests/ipc.rs` and `kernel/src/tests/spawn.rs` with the existing `ExitStatus::Faulted(14)` assertions. | The current wait ABI carries the x86-64 vector. The x86-64 adapter supplies it at the boundary. ARM64 has no such number, so its adapter cannot fill this record. `ExitInfo` of ADR 0050 replaces it, and legacy ABI removal deletes the old record. The old record exists on x86-64 only. It keeps 13 for a breakpoint, and 255 for an end that it cannot name. |

## Verification

The layout checker must accept an ARM64 directory and reject an unknown
architecture, an architecture-only multiline import, a renamed assembly
macro, a target condition in common code, and a `forced-target` assignment. The memory, user entry, fault, scheduler,
console, clock, and device cases must preserve behavior. Repeat the mixed
workspace check, explicit target selection evidence, and release archive
comparison after the complete switch on macOS and Ubuntu. ARM64 behavior
requires its own guest tests.

See [Target architectures and kernel execution](0034-architecture-boundary-and-kernel-execution.md),
[Kernel invariants](../invariants.md), and the Arm guides to
[exception entry](https://developer.arm.com/-/media/Arm%20Developer%20Community/PDF/Learn%20the%20Architecture/Exception%20model.pdf)
and [instruction cache maintenance](https://developer.arm.com/community/arm-community-blogs/b/architectures-and-processors-blog/posts/caches-self-modifying-code-implementing-clear-cache).
