# ADR 0044: Kernel ABI version, entry library, and the one break

- Status: accepted
- Date: 2026-12-28

## Decision and scope

The kernel ABI has a version. Each program records the version it was
built for, and the loader refuses a program it cannot serve. New calls are
added beside the present 29 calls until one release removes the old ones
and freezes the rest as version 2.0. From the candidate onward, programs
reach the new calls only through a library that the kernel supplies.

The table names the work that builds each part. The [status log](../status.md)
says what exists.

| Part | Built by |
| --- | --- |
| Version constant, program note, loader check, provisional numbers | Memory objects and mappings, Mechanisms stage |
| Native fault ports, calls 112 to 115 | Built in ABI 1.22, see [ADR 0050](0050-exceptions-and-foreign-execution.md) |
| Foreign execution, see [ADR 0050](0050-exceptions-and-foreign-execution.md) | Foreign processes with `int 0x80` and `syscall`, start reports, and answer 3 are built in ABI 1.24 (native `syscall` reports class 3 naming the two-byte `0f 05` opcode, `rcx - 2`). ABI 1.25 adds ticketed memory copies, calls 116 and 117. ABI 1.26 adds `fault_stop` as call 118. |
| Entry library, `console_write`, and the candidate | Kernel interface candidate, Service boundary stage |
| New source for `time` | Move of the clock to a service, Service boundary stage |
| Removal of the old calls, version 2.0, freeze | Kernel interface break, Service boundary stage |

[ADR 0033](0033-kernel-abi-transition.md) sets the order of the transition.
This record adds the rules it left open. The stages are in the
[roadmap](../roadmap.md).

## Version rules

A version is `major.minor`, two `u16` values, published as constants in
`protocols/kernel-abi`.

| Version | Meaning |
| --- | --- |
| 1.0 | The 29 calls that exist today. They keep their numbers and meaning until the break. |
| 1.n, n above 0 | 1.0 plus provisional calls. Every change to a provisional call or record raises the minor. A later minor can change or drop it. |
| Candidate | The first 1.n that is complete for what exists then |
| 2.0 | The last 1.n without the old calls. Frozen. |
| 2.n | 2.0 plus additions |

Versions after the candidate may add to it, and may correct it from
evidence, until 2.0. The break itself adds nothing. The evidence for the
freeze must come from the last 1.n. If it does not support that version, the
freeze waits. Release notes mark every provisional call.

[ADR 0063](0063-delegated-process-control.md#the-old-path) changes two details of
what a 1.0 program sees when a child ends. Both are built, and the version did not
rise for them. They change no call, record, number, or error, and 1.0 has no minor
version of its own that could rise.

### Where a program records its version

The program file carries one ELF note in a `PT_NOTE` segment.

| Offset | Field | Size | Value |
| --- | --- | --- | --- |
| 0 | Name size | `u32` | 6 |
| 4 | Descriptor size | `u32` | 8 |
| 8 | Type | `u32` | 1 |
| 12 | Name | 8 bytes | `Axiom`, a zero byte, and two zero bytes of padding |
| 20 | Major | `u16` | Major version |
| 22 | Minor | `u16` | Minor version |
| 24 | Flags | `u32` | 0 |

The ABI crate defines the note, and the runtime crate emits it, so a program
records the version of the ABI crate it was built with. A static in that section
of the ABI crate would break host builds on macOS, and the kernel would carry it.
A file can hold other notes beside it. The parser follows these rules:

- It reads every `PT_NOTE` segment with the alignment that the segment declares,
  4 or 8. The values 0 and 1 count as 4. Any other value is an error.
- Offsets count from the start of the segment. Each segment must lie inside the
  file, and each header, name, and descriptor inside its segment. This also
  holds for notes that are ignored. Padding after the last descriptor can be
  missing.
- A note whose name begins with the five bytes `Axiom` must match the table in
  every field except the two version numbers, and must lie in a segment with
  4-byte alignment. Otherwise it is an error.
- Every other note is ignored.

`elf-check` holds the one parser. The image packer, the kernel's bootstrap,
and the process loader all use it. The linker scripts of the present programs
discard every note, so they must keep this one. The packer refuses a program
without a note, except archived programs it is given by name. A lost note
therefore stops the build.

### What the loader does

The loader reads the note from the file before it maps anything. A launcher
that starts a foreign program selects that mode first, and none of these
rules apply.

| Note | Result |
| --- | --- |
| An error under the rules above, or two Axiom notes in the file, also in different segments | `InvalidImage` |
| No Axiom note | The program is version 1.0. |
| 1.0, and this kernel has the version 1.0 calls | Accepted |
| 1.0, and this kernel does not have them | `AbiMismatch` |
| 1.n with n above 0, and the kernel has the same version | Accepted |
| 2.n, and the kernel has major 2 and minor n or higher | Accepted |
| Any other version | `AbiMismatch` |

`AbiMismatch` is error code 21. A refused program creates nothing. The kernel's
`spawn` returns the code alone, and the kernel prints both versions on the console.
The process loader that replaces `spawn` returns both versions as fields of its
failed reply. `process_create` of [ADR
0063](0063-delegated-process-control.md#failures) will use the same table and return
the same code. A runtime built for 1.0 does not know code 21 and shows it as
`InvalidArgument`.

### Provisional calls before the candidate

Until the candidate, provisional calls use the trap and registers of version 1,
with numbers from 64 up. Only a program with a 1.n note reaches them. A 1.0
program gets `InvalidArgument`, as for any unknown number. The candidate removes
these numbers. A 1.n program may also use the old calls until the break.

## Entry library

`libaxiom-kernel` is a small ELF shared object that is part of the kernel
image. It has one read-only segment and one executable segment. It has no
writable data, no relocations, no thread-local storage, and no state.

- **Contract.** The exported symbols are the ABI. Trap instructions,
  registers, and call numbers are private to the kernel and its library, and
  can differ between architectures and releases.
- **Names.** A symbol is `axiom_` plus the operation, such as
  `axiom_channel_send`. Its ELF symbol version is `AXIOM_PROVISIONAL` before
  the freeze, `AXIOM_2.0` for the frozen set, and `AXIOM_2.n` for one added in
  2.n. The ABI crate holds the version name, so the freeze needs a rebuild and
  no source change. A name never changes meaning. A replacement gets a new
  name.
- **Calling.** A function takes up to six integer arguments in the C
  convention of the architecture. It returns two `u64` values, `status` and
  `value`, as a C structure. Both supported conventions return that structure
  in two registers.
- **Mapping.** The note decides. The kernel maps the whole library into each
  process whose program was built for the candidate or a later version, at an
  address it chooses near the top of the native range. The native range still
  governs executable images and entry records built by the native loader. No handle to the library
  exists, so no program can ask for another mapping of it. Unmap and permission
  changes return `AccessDenied`.
- **Kernel version.** The library carries the version note above. A program
  or a loader reads the kernel's version from it.
- **Static programs.** The first argument register at program entry holds the
  address of the library's ELF header, see [Program start](#program-start). The
  runtime uses the dynamic entries `DT_HASH`, `DT_SYMTAB`, `DT_STRTAB`,
  `DT_VERSYM`, `DT_VERDEF`, and `DT_VERDEFNUM`, checks each name and version, and
  fills a table of addresses before `main`. If a symbol is missing, the runtime
  executes an invalid instruction and the program ends with a fault. The version
  check makes that a defect in the program or the kernel.
- **Dynamic programs.** They use the same symbols. `DT_SONAME` is
  `libaxiom-kernel.so.2`.

A trap instruction inside the library's executable segment reaches the new calls.
One at any other address reaches the numbers of version 1, and after the
break it raises the invalid instruction fault. The CPU saves the address after
the trap instruction. The kernel subtracts the length of the instruction and
checks the result, so the address of the instruction itself decides. The check
keeps call numbers private. It is not an authority check. Handles and rights
decide what a call can do.

A process bound for foreign execution has no entry library. None of its
trap instructions reach a native call. The process decides the route, never the
instruction. [ADR 0050](0050-exceptions-and-foreign-execution.md) says how such a trap
is delivered.

### Program start

| Program | Argument registers at entry | Entry library |
| --- | --- | --- |
| 1.0 | The four grants, then the address and length of the argument bytes | None |
| 1.16 to the last version before the candidate | First 0, then the address of the start record. The others are 0. | None |
| Built for the candidate or later | First the library's ELF header, then the address of the start record. The others are 0. | Mapped |

[ADR 0063](0063-delegated-process-control.md#the-start-record) has the start record. It
replaced a fixed record of 48 bytes that this ADR had, before any program used that one.
The first two rows are built. Versions 1.1 to 1.15 had the registers of 1.0. This kernel
refuses their programs with `AbiMismatch`, as it does every provisional version but its own.
The only one of them that is meant for a release is 1.13, for 0.8.0.

An archived 1.0 program therefore starts the same way on every release until the
break. `spawn` fills in either form, whatever the version of its caller.

### Native trap instruction

ARM64 uses `svc #0`. On x86-64 native programs start with `int 0x80`, which
works today. The per-CPU `syscall` entry (without `swapgs`, returning through
the single `iretq`) is built for foreign processes
([ADR 0050](0050-exceptions-and-foreign-execution.md#syscall-without-swapgs)),
while native `syscall` reports an invalid-instruction fault naming the
two-byte `0f 05` opcode (`rcx - 2`, without any prefix bytes). Under QEMU
`-icount`, a forwarded foreign call takes 14,902 guest instructions via
`int 0x80` and 14,913 via `syscall` (4 kernel entries, 2 thread switches, and
2 address-space switches each; see [DEVELOPMENT.md](../DEVELOPMENT.md#fault-port-cases)).
No real-hardware timing compares native `int 0x80` and `syscall` yet.

The candidate work measures both through the entry library on real hardware
and decides. If the results are close, Axiom keeps one path for native and
foreign programs instead of the faster one. The library hides the instruction,
so the choice changes no program.

## Records, errors, and additions

These rules apply to every new call.

- **Handles.** A handle is an opaque `u64` in every new record, result, and
  call. The record tables of ADR 0045 and [ADR 0046](0046-handles-and-messages.md)
  write this type as `Handle`. Until the break the kernel issues only values
  that fit in 32 bits, so the old calls and records keep working.
  The result array of `process_install` uses the same width. Each entry names
  a handle in the stopped target process, for use in its start record.
- **Records.** Fields have fixed widths, little-endian order, and natural
  alignment inside the record. The type is `#[repr(C)]` with no hidden padding.
  A layout test pins its size and offsets. The kernel copies bytes, so a
  pointer to a record needs no alignment.
- **Rights and kinds.** Both are `u32` in records. Present values keep their
  bits and numbers.
- **Unknown input.** An unknown right or flag, or a reserved input field that is
  not zero, returns `InvalidArgument`.
- **Unknown output.** A program ignores reserved output fields. It keeps the raw
  number of an unknown kind, right, or error code, and guesses no meaning.
- **Results.** Status 0 is success. On failure, `value` is 0. Codes 1 to 127
  mean the call had no effect. Codes 128 and up mean an effect is possible and
  the caller has to check. The old file calls do not follow this split.
- **No effect.** In all three records this means no effect that a program can
  observe, except memory use and which pages are in memory. One more exception is
  `fault_receive`, whose result `Busy` can change where a later fault of the caller
  goes, see [ADR 0050](0050-exceptions-and-foreign-execution.md). A running thread
  can also use a page of an unfinished map before a revocation or a `job_kill` takes
  the page back, see ADRs 0045 and 0048. The same holds for a change that is given
  up because the process of its address space has ended, see [ADR
  0063](0063-delegated-process-control.md). And `fault_stop` can return `NotFound` after
  another thread has received the report that it asked for, if the foreign thread or the
  port ends in between.
- **Architecture.** Generic records name no register, vector, or page size.
  Register state, fault detail, and thread-local setup live in
  `abi::arch::<architecture>`. A program reads the page size from the kernel.

| Change after 2.0 | Class |
| --- | --- |
| A new call or record | Addition, new minor |
| A new object kind, right, flag, or error code, or a use for a reserved field, if every operation that was valid keeps its result and old programs still decode it | Addition, new minor |
| Anything else, such as a changed size, offset, meaning, or default, a removed call, or a new error for input that used to work | Break, needs a new major |

Numbers of error codes, kinds, and rights are never reused. The break
renumbers calls only.

## What the break removes

| Version 1 calls | At the break |
| --- | --- |
| `open`, `seek`, `truncate`, `stat`, `readdir`, `mkdir`, `unlink`, `rmdir`, `rename`, `sync` | Removed. The filesystem protocol replaces them. |
| `net_send`, `net_receive`, `net_info` | Removed. The network driver protocol replaces them. |
| `spawn` | Removed. The process loader replaces it. |
| `wait` | Removed with its exit record. The process-control calls replace it. |
| `channel`, `send`, `receive` | Removed. See ADR 0046. |
| `read`, `write` | Removed. See the console rule below. |
| `wait_any` | Open, see the table of open decisions. |
| `exit`, `close`, `duplicate`, `yield`, `sleep`, `ticks`, `time`, `random` | Kept as library functions with private numbers. |

The break also removes the `File`, `Directory`, and `NetDevice` kinds, the published
trap vector and call numbers, the version 1 entry registers, the build switch, and
the legacy boot profile. The rule that closing the last process handle ends the
process stays, as the default of `process_create` in [ADR
0063](0063-delegated-process-control.md).

These error codes retire with the calls that return them. Their numbers stay
unused.

| Codes | Returned only by |
| --- | --- |
| 9 `NotDirectory`, 10 `IsDirectory`, 11 `NotEmpty`, 12 `NoSpace`, 13 `InvalidPath`, 17 `Corrupted` | File calls |
| 16 `Io` | File and network device calls |
| 15 `InvalidImage` | `spawn`. The process loader's protocol has its own outcome for it. |

Code 21 `AbiMismatch` stays, because `process_create` returns it.

There are no compatibility shims. A version 1 program is refused, never
translated. Until the break, the old kernel code stays behind one build
switch, and archived version 1.0 programs must keep running on each release.
The old calls get no new feature. They only
learn to check and pass on the new right `TRANSFER`, see ADR 0046. They report later
conditions, such as a quota, with the codes of 1.0. A kept call does so only through the
version 1 trap. Through the library it returns the new code.

Release notes for each minor list additions and changed provisional calls.
The notes for 2.0 list every removed call, its replacement, and the steps to
migrate a program.

**Console.** The general `read` and `write` calls go at the break. The candidate
has `console_write(console, pointer, length)`, which needs a `Console` handle
with `WRITE`. It sends all of up to 1,024 bytes to the kernel's serial output and
returns the length, or it returns an error and sends nothing. The candidate sends
ordinary input through a user-space serial driver and channels. ABI 1.23 implements
the ownership handoff. The kernel keeps output and line settings, and the process that
holds the serial interrupt receives input through a mediated row. The existing console
calls can still drain input that the kernel buffered, and the kernel takes the receiver
back when that interrupt handle closes. Only test images hand out the grant today.
[Serial input ownership](0060-device-access-from-user-space.md#the-serial-port)

## Calls that need no handle

A call needs no handle only if it touches the caller's own state or memory
that the caller has mapped, reads a clock, draws random bytes, or creates a new
object that is charged to the caller. The list is closed. A later record that adds such a
call must extend it.

| Call | Reason |
| --- | --- |
| `exit`, `yield`, `sleep` | Act on the caller |
| `ticks`, `time`, `random` | Read or draw a value that no other program owns |
| `channel`, and `channel_create` in ADR 0046 | Create an object |
| `memory_create`, `address_space_self` in [ADR 0045](0045-memory-objects-and-user-copy.md) | Create an object, or a handle to the caller's own address space |
| `domain_create` without a parent in [ADR 0049](0049-revocation-domains.md), `fault_port_create` in [ADR 0050](0050-exceptions-and-foreign-execution.md) | Create an object |
| `thread_self`, `thread_create`, `thread_exit`, `thread_set_pointer` in [ADR 0059](0059-threads-thread-local-storage-and-vector-state.md) | Act on the calling thread, or create a thread in the caller's own process. With a process handle, `thread_create` needs `WRITE` on it. |
| `process_create` in [ADR 0063](0063-delegated-process-control.md) | Creates a stopped process and its address space |
| `clock_read`, `clock_info` in [ADR 0061](0061-atomic-waits-wait-sets-timers-and-clocks.md) | Read a clock |
| `atomic_wait`, `atomic_wake`, `wait_set_create` in ADR 0061 | Act on memory that the caller has mapped, wake threads of the caller's own process, or create an object |
| `fault_bind` with the target 0 and the port 0 in ADR 0050 | Ends a binding of the caller |

**`ticks` guarantees** the count of ticks since boot. One tick is 1/100
second on every architecture, whatever timer the hardware has, because
service protocols express deadlines in ticks. The count never goes back. If
one thread reads it and then causes another thread to read it, the second
value is not smaller, on any CPU. It does not follow changes to the wall
clock. `clock_read` gives the same count in nanoseconds.

**`time` stays a call without a handle** after the clock moves to a service.
It returns whole seconds of UTC since the Unix epoch, computed by the kernel as
clock 3 of ADR 0061 plus an offset. Clock 3 equals the monotonic clock until
system sleep exists. The value can jump in either direction, so
a program never uses it for a deadline. It returns `Unavailable` while no offset
is set. It also returns `Unavailable` when a policy for a group of programs hides
the date. No such policy exists yet. Naming the result now makes one an addition.

The kernel sets the offset at boot, as today, until the clock moves to its
service. The legacy boot profile keeps that until the break. Afterward only the
time service sets the offset, through a clock object, and the kernel keeps
the last offset if that service ends.

## Alternatives

| Alternative | Why not |
| --- | --- |
| Stable call numbers, as today | They turn registers and trap instructions into a contract on each architecture. |
| A table of function pointers instead of ELF symbols | Smaller to read for a static program, but a dynamic linker would need a second contract. |
| A program maps the library through a handle | A second mapping would need its own refusals, and a loader could supply the wrong file. |
| 32-bit handles for good | A slot is retired after 65,535 uses. With today's 256 slots a process can receive 16,776,960 handles in its life, and then every receive fails. Larger tables only delay that. |
| A size field at the front of each record | Lets one record grow, but every call must then handle each size it ever had. |
| Accept any 1.n program with a lower minor | Provisional calls would become promises before they are tested. |
| Compatibility shims after the break | They would keep the file and network paths in the kernel. |
| `time` as a request to the time service | Each file time or certificate check would need a grant and a message. The value gives no power over another program. |
| A kernel call that reads the console | It keeps an input driver, its buffer, and the claim on input in the kernel. |

Zircon also supplies its calls as an ELF library with a symbol contract and checks the
calling address, see its [vDSO
document](https://fuchsia.googlesource.com/fuchsia/+/refs/heads/main/docs/concepts/kernel/vdso.md).
Linux gives programs a kernel library with versioned symbols, see
[vdso(7)](https://man7.org/linux/man-pages/man7/vdso.7.html).

## Consequences

- The page that holds the library and the symbol lookup are a cost for each
  program. The candidate work records the page count.
- Every program is rebuilt for each provisional minor and once more for 2.0.
- Two entry paths exist until the break. Tests must cover both.
- The limit of 65,535 uses for each handle slot stays until the break. A process
  that reaches it gets `OutOfMemory`.
- The rule on published numbers in [Development](../DEVELOPMENT.md) changes at
  the candidate. From then on it covers symbols, records, kinds, rights, and
  error codes, not call numbers.

## Open decisions

| Decision | Owner | Deadline |
| --- | --- | --- |
| Native trap instruction on x86-64 | Candidate work, from the measurements | In the candidate |

ADR 0061 has settled the clocks and their object, their resolution, system sleep,
and what becomes of `wait_any` and `channel_wait`. The second one is gone.
`object_wait` has replaced it in ABI version 1.11, and no later call gets its number
73. [ADR 0063](0063-delegated-process-control.md) has settled what a program finds at its start.

## Invariants, tests, and evidence

[Invariants](../invariants.md) that change: H1 and H3 for the handle width, U4
for the entry registers, U6 for traps and unknown calls, U10 and U11 for the
note check, R1 and R2 for the packer, R3 and R5 for program start, C1 for
console input, and A1 for the clock at boot.

| Test | Shows |
| --- | --- |
| Host tests of the note parser: each row of the loader table, truncation at every byte, and a wrong value in each fixed field | The stated result, and never a fallback to 1.0 for a damaged Axiom note |
| Host tests of the note parser: a name without its zero byte, an Axiom note in a segment with alignment 8, and two Axiom notes in one segment and in two | `InvalidImage` |
| Host tests of the note parser: build-id and property notes with alignment 4 and 8 beside a valid Axiom note, and one of them damaged | Accepted, then `InvalidImage` |
| An archived 1.0 program that uses its first grant, and a candidate program that finds a symbol and uses the same grant, on one kernel | Both work. The first has no library in its address space. |
| Packing a program without a note | The packer refuses it, and accepts a named archived one |
| Guest start of programs with no note, 1.0, the exact minor, and a different minor | The accepted and refused cases, with unchanged object counts after a refusal |
| A call number from 64 up from a 1.0 and a 1.n program | `InvalidArgument` for the first, the call for the second |
| Layout test per public record | Size and offsets on both architectures |
| Candidate fixture built outside the source tree | Finds each symbol, reads the kernel's version, and receives each documented error that this kernel can return. `AuditUnavailable` is tested with the audit service. It runs again, rebuilt, on 2.0. |
| Unmap, partial unmap, and permission change of the library | `AccessDenied`, and the library still works |
| Trap from outside the library | Reaches only version 1 before the break, and faults after it |
| Trap instruction that ends exactly where the executable segment starts, and one that ends exactly where it ends | Outside the library, and inside it |
| Archived 1.0 programs | Run on each release until the break. Then the loader refuses them and reports both versions. |
| `time` before and after the offset is set, and after a jump back | `Unavailable`, the set value, and an unaffected `ticks` |
| `console_write` without `WRITE`, with a bad buffer, and with too many bytes | The stated error and no output |

Before the freeze, the ABI document names the test that exercised each
frozen guarantee on each architecture.

A compile check on the pinned toolchain confirmed the size and offsets of the
note, and that the two-value result uses `rax` and `rdx` on
`x86_64-unknown-none` and `x0` and `x1` on `aarch64-apple-darwin`. The
freestanding ARM64 target is unchecked. The version note, its check by the packer and the
loader, the provisional numbers, and the first two rows of the table under "Program start"
are built, and the `abi-version` and `spawn` cases run them in QEMU. The entry library,
`console_write`, the candidate, and what comes after it have not been built or run.

This record extends ADR 0033 and [ADR
0035](0035-boot-artifacts-and-program-validation.md). It revisits
[0007](../archive/adr/0007-abi-and-handle-table.md) and
[0009](../archive/adr/0009-ring-3-and-syscall-boundary.md).
