# ADR 0015: User `spawn` and `wait`, the entry convention, and the user runtime

- Status: accepted (M12); amended by
  [ADR 0020](0020-channels-and-first-service.md): `sh` now grants
  `DUPLICATE` too
- Date: 2026-09-30

## Context

Until M12, only the kernel could create processes, passing up to four
handles in registers. A user-space shell must start programs, pass them
arguments and a subset of its own handles, and wait for them. The kernel
shell stays as a recovery console, so control of the console has to move
between the two and back.

## Decision

**Syscalls (frozen by rule 9).**
- `SPAWN = 17`: `spawn(file, grants, grant_count, args, args_length)`.
  - `file`: a `File` handle holding `READ`. The kernel reads the whole file
    (at most `MAX_PROGRAM_BYTES` = 192 KiB, refused before allocating), and
    `elf-check` validates it.
  - `grants`: `grant_count` (at most 4) 8-byte records `{handle: u32,
    rights: u32}`. The rights field's high 16 bits must be zero, and its low
    bits known rights. Each record delegates one of the caller's own handles
    into the child. The source needs `DUPLICATE` and every requested right
    (H4).
  - `args`: at most 256 bytes, copied into the child.
  - **Result:** a `Process` handle in `rdx` holding only `READ`. The child is
    already started.
- `WAIT = 18`: `wait(process, pointer)` blocks until the child has exited or
  faulted. It then writes a 16-byte `ExitStatus` record: kind `u32` (1
  exited, 2 faulted), a zero `u32`, and value `u64` (the exit code, or the
  exception vector). Waiting again returns the same record.
- **Error:** `InvalidImage = 15`, for a file that fails `elf-check` or is
  too large.
- **Validation order (U6):**
  1. the file handle (slot, generation, kind, rights);
  2. counts and lengths;
  3. both user ranges;
  4. then each grant, delegated in the same all-or-nothing `create` as a
     kernel spawn (O5).

  Any failure leaves every count unchanged (the `spawn` case checks this).
- **Zero-length buffers:** they read no memory, so their pointers are not
  checked. This applies to `spawn`'s arrays and to the path of every file
  syscall. (M12 fixed this for paths: an empty Rust `&str` has a dangling,
  non-null pointer.)

**Entry convention.** A program starts at its ELF entry in ring 3 with:
- `rdi`, `rsi`, `rdx`, `rcx`: the granted handles, in order (0 where none;
  0 is never a valid handle);
- `r8`, `r9`: the address and length of its argument bytes, copied to the
  top of its stack;
- `rsp`: 16-byte aligned, just below the arguments;
- every other general register 0.

The stack layout, program page budget, grant count, and argument limit live
in `abi::process`, shared by the kernel and the host packer (R5).

**Lifetime: a child lives as long as a handle to it.**
- The `Process` handle has no `DUPLICATE`, so it cannot be passed on.
  Closing it kills the child. So does destroying the parent, whose handle
  table closes with it.
- This reuses M9's rule (the last reference destroys the object) without
  adding orphans, re-parenting, or zombies. No process can hold a handle to
  itself or an ancestor, so there are no cycles.
- *Rejected: letting orphans run to completion.* That would need a new
  owner for them (a reaper), and ownership outside the handle model.

**Waiting.** `wait` blocks the calling thread on a new `Block::Child(slot)`,
with no lock held (S2). The scheduler wakes it once the child's thread has
finished, or its slot was freed; the waiter then checks again (S6). The
process object keeps its exit status until its last handle closes.

**User runtime (`runtime/native`, `no_std`, forced to
`x86_64-unknown-none`).**
- **Entry:** `_start` realigns the stack and calls into Rust, which builds a
  `Start` (the granted handles by slot, and the argument bytes) and calls
  the program's `main!` function. The function's result is the exit status.
- **Syscall wrappers:** typed wrappers for every syscall, returning
  `AxiomError`, plus `Out`, a `fmt::Write` sink for the console.
- **Panics:** the panic handler prints `panic: …` to the console in slot 0,
  if there is one, and exits with 101.
- **No heap:** programs stay allocation-free.
- **Programs:** each is a workspace crate `user-<name>`, with its own
  `build.rs` and linker script.
- **Conventions:** by the shells' convention, slot 0 is the console and slot
  1 the base directory. Exit status 0 means success, 1 failure, and 2 a
  usage error.

**The shells and the console.**
- **`sh`** is `shell-core` in ring 3, with builtins `help`, `echo`,
  `clear`, and `exit`. Any other name runs `/bin/<name>` beneath its base
  directory. The child gets the console and the base directory with `READ`
  and `WRITE`, but never `DUPLICATE`, and the rest of the line as its
  arguments. `sh` waits for the child, and reports a non-zero exit or a
  fault. It reads the console only between commands, so a running child
  has the console to itself.
- **`usermode <program> [arguments]`** in the kernel shell spawns
  `/bin/<program>` with the console and the root directory. It grants
  `READ`, `WRITE`, and `DUPLICATE`, so a shell can pass them on. The child
  is the kernel shell's foreground job: it owns console input from the
  moment it starts until it is reaped (C1).
- **Returning to the kernel shell:** `sh`'s `exit`, or a crash, hands the
  console back.
- **One line per poll:** `shell-core` handles at most one line per poll.
  Otherwise, a line typed right after `usermode sh` could be consumed by
  the kernel shell before `sh` ever ran. The `spawn` case checks this.
- *Rejected: a key sequence that reaches the kernel shell while `sh` runs.*
  It is unneeded while `sh` can exit, and would have to avoid running shell
  logic in the interrupt handler (I1).

## Consequences

- There is no current directory beyond the base directory handle, and no
  environment, pipelines, redirection, or job control.
- The limits are fixed: 8 user threads (one per ring-0 stack, so a shell
  plus up to 7 more), 64 objects, 16 handles per process, 4 grants, and
  256 bytes of arguments. The `spawn` case checks that running out of
  threads is a clean `OutOfMemory`.
- A hung `sh` cannot be escaped without a reboot.
