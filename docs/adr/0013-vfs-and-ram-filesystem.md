# ADR 0013: VFS protocol, RAM file system, and file handles

- Status: accepted (M11)
- Date: 2026-09-30

## Context

M12's user-space shell and tools (`ls`, `cat`, `write`, `mkdir`, `stat`) need
files. M14–M16 will add FAT32 behind the same interface, delete files, and
save safely with `rename`.

ARCHITECTURE §10 puts path resolution and file systems in services, reached
through handles. That needs IPC, which does not exist yet. M11 therefore adds
one in-kernel file system as scaffolding, shaped so it can move behind IPC
later.

## Decision

**Layers (`system/filesystem/vfs`, `no_std` + `alloc`, host-tested).**
- **`FileSystem` is the node protocol.** Operations take node ids and single
  names, never paths:
  - lookup, open (pin), close (unpin), stat, read, readdir;
  - create, mkdir, write, truncate, unlink, rmdir, rename.

  Mutating operations default to `Unsupported`, so a read-only backend (M14)
  implements only what it has. `seek` is not a backend operation: offsets
  belong to open-file descriptions.
- **Namespace functions** (`open`, `mkdir`, `unlink`, `rmdir`, `rename`)
  validate and normalize a path, then walk it with `lookup` from a base
  directory. This is the role a namespace/VFS service would take.
- **`OpenFile`** is the open-file description (below).
- **`RamFs`** is the only backend.

**Paths.** A path is resolved beneath a directory handle, which acts as its
root; there is no ambient root.
- It must be valid UTF-8, at most 256 bytes, with no NUL or other control
  characters.
- Each name is at most 64 bytes, and the normalized path has at most 16
  components.
- Empty components and `.` are skipped, and `..` removes the previous
  component.
- A `..` with nothing to remove is `InvalidPath`: it would escape the base.
- Normalization is lexical, which is exact because there are no symbolic
  links.
- The empty path (or `/`) names the base itself. Operations that need a
  parent and a name reject it with `InvalidPath`.

**RAM file system.**
- A table of generation-checked node slots, bounded and reserved up front.
- Files are 4 KiB blocks, allocated on first write. Holes have no block and
  read as zero, and bytes past a file's end in an allocated block are always
  zero.
- Directories keep entries sorted by name, so `readdir` order is
  deterministic.
- **Limits (kernel):** 128 nodes, 1 MiB of file data, 512 KiB per file, and
  64 entries per directory. Exceeding one is `NoSpace`.
- **Failure leaves no trace.** Every allocation is fallible and happens
  before any change: writes are all or nothing, and rename checks and
  reserves before moving anything. A failed operation leaves the tree
  unchanged, and `RamFs::check` verifies the whole structure in tests.
- **Heap:** the kernel heap grows deliberately from 256 KiB to 2 MiB, still
  mapped once at boot. The file system's budget sits well inside it.

**Objects and handles (ABI kinds `File = 8`, `Directory = 9`).**
- **Objects:** a `File` object is an open-file description, and a
  `Directory` object is an open directory. Both pin their node, so an
  unlinked node lives until its last description or directory handle
  closes.
- **Root handle:** the kernel holds one boot handle to the root directory
  (READ, WRITE, DUPLICATE), and delegates it to processes like any other
  handle.
- **Rights:** no new rights are needed.
  - `READ` on a directory allows traversal and listing; `WRITE` allows
    creating, removing, and renaming entries beneath it.
  - `READ` and `WRITE` on a file allow reading and writing its contents;
    `DUPLICATE` works as usual.
  - A handle opened beneath a directory handle gets at most that handle's
    rights (H4). `ADMIN` is not a file right.

**Open-file description semantics.**
- **Sharing:** each `open` creates a new description. `duplicate` and
  delegation share it, and therefore share the offset and append mode.
  Rights are per handle.
- **Reads** start at the offset and advance it; they return 0 at end of file.
- **Writes** are all or nothing at the offset, and advance it past the
  data. Writing past the end leaves a zero-filled hole.
- **Append mode:** each write first moves to the current end. This is
  atomic, because syscalls are not preempted (S1).
- **Seek** from the start, current offset, or end. A negative or
  overflowing result is `InvalidArgument`; an offset past the end is
  allowed.
- **Close:** closing a handle drops one reference. The last reference
  destroys the description, unpinning its node, and a node with no name
  and no pins is freed.

**Syscalls (frozen by rule 9).**
- **`read` (6) and `write` (1)** accept `File` handles as well as the
  console, with the same validation and the same 1,024-byte limit. File
  reads never block.
- **New calls:**
  - `OPEN = 8`: `open(dir, path, len, flags)`. The low 16 bits of `flags`
    are the requested rights. The options above them are `CREATE`,
    `EXCLUSIVE`, `TRUNCATE`, `APPEND`, and `DIRECTORY`. Opening a directory
    returns a `Directory` handle.
  - `SEEK = 9`
  - `TRUNCATE = 10`
  - `STAT = 11`: writes a 16-byte record (kind, reserved, size).
  - `READDIR = 12`: stateless, by index; writes a record of kind and name
    length followed by the name, and returns 0 past the end.
  - `MKDIR = 13`
  - `UNLINK = 14`
  - `RMDIR = 15`
  - `RENAME = 16`: a file replaces a file atomically; a directory cannot
    move beneath itself.
- **Errors:** `NotFound = 7`, `AlreadyExists = 8`, `NotDirectory = 9`,
  `IsDirectory = 10`, `NotEmpty = 11`, `NoSpace = 12`, `InvalidPath = 13`,
  and `Unsupported = 14`.
- **Validation order:** the handle (slot, generation, kind, rights), then
  flags and lengths, then user memory (U6). Only then does a call touch the
  file system.

**Locks.** The file system lives behind `FS`. The order is `OBJECTS`, then
`FS`, then the heap. Destruction releases pins after `OBJECTS` is dropped
(O3), and no interrupt path touches `FS`.

**Testing through ring 3.** QEMU cases drive every file syscall from ring 3
through an embedded *syscall proxy*. It is a user program that makes the
syscalls posted to a mailbox page in its own address space, so the tests
exercise real handle tables and user pointers.

## Consequences

- Files exist only in memory and vanish at reboot; persistence comes with
  FAT32 (M14–M15).
- Kernel-resident path resolution is an interim deviation from ARCHITECTURE
  §10. The `FileSystem` trait and the namespace functions are the seam where
  it moves into services once IPC exists.
- `readdir` by index is not stable under concurrent modification (entries
  shift).
- There are no mounts, symbolic links, per-user permissions, `mmap`, or
  POSIX completeness.
