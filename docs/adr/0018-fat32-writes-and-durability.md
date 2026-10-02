# ADR 0018: FAT32 writes, durability, and failure behavior

- Status: accepted (M15)
- Date: 2026-10-01

## Context

M14 mounted the data disk's FAT32 volume read-only at `/disk` (ADR 0017).
M15 makes it writable and persistent: files written through `sh` must
survive a reboot and look the same to a host tool. M16's editor builds on
this.

FAT32 has no journal. A crash between two related sector writes leaves the
volume inconsistent, and the format cannot say so. The block layer can
already write and flush the data disk (ADR 0016, D5). What it lacks is an
order for those writes, a durability promise for user programs, and
defined behavior when the device, the space, or the volume fails.

## Decision

### Writing

**Write-through, no write-back cache.**
- Metadata (FAT, directory, FSInfo sectors) goes through the 16-sector cache
  and is written to the device in the same call. File data is written
  directly, and cached copies of those sectors are dropped.
- Every `write`, `truncate`, and namespace syscall has reached the device
  (though perhaps only its write cache) when it returns. No dirty state
  lives only in kernel memory, so nothing is lost by closing, killing, or
  faulting a process.
- *Rejected: a write-back cache.* It saves requests, but it needs a flush
  path on every exit and loses data on a kernel panic.

**Ordering, per operation.** Each operation's writes come in an order that
leaves at most a lost cluster, a too-long chain, or an orphaned long name
if interrupted. Only a rename, between its two steps, leaves one file
named twice:
- **Extend:** take free clusters (FAT entries, every copy), link them to
  the chain's end, zero any gap, write the data, then write the entry's
  size.
- **Shrink:** write the entry's size first, then end the chain at its new
  length and free the rest.
- **Create:** long-name entries first, then the short entry (the name
  appears in one sector write).
- **Delete:** mark the short entry deleted (the name disappears in one
  write), then its long-name entries, then free the chain.
- **mkdir:** allocate and zero the cluster, write `.` and `..`, then add
  the entry. If the entry cannot be added, the cluster is freed again.
- **Rename:** add the new entry, then delete the old one. A directory's
  `..` is updated last.
- **Rename onto a file:** rewrite the target entry's cluster and size in
  one sector write, then delete the source entry and free the old chain.
  The target name always names a complete file, either the old one or the
  new one.
- **Every change** updates every mirrored FAT copy (FAT 1 first).

**Allocation.**
- Free clusters are counted once (one pass over the FAT), then kept exact
  by every allocation and free.
- An operation checks the space it needs first, so `NoSpace` changes
  nothing. A write is all or nothing.
- The search for free clusters resumes after the last one taken.

**Names.**
- An upper-case 8.3 name (`UPPER.TXT`) is stored as a short entry only.
- Any other storable name gets long-name entries holding its exact case,
  plus a unique `BASE~N` alias (`N` < 1,000).
- Storable names exclude `"*:<>?\|`, control characters, a leading space,
  and a trailing space or dot. Others are `InvalidPath`.
- Lookup still ignores case (ADR 0017), so `HELLO.TXT` cannot be created
  beside `hello.txt` (`AlreadyExists`).
- **Timestamps:** there is no wall clock, so every entry M15 writes is
  dated 1980-01-01, the FAT epoch.

**FSInfo.** It is not maintained. The first change after a mount sets its
free count and next-free hint to unknown (`0xFFFFFFFF`), which FAT
implementations recompute. (`fatfs` trusts an FSInfo it wrote itself:
`mkfatdisk` therefore counts free space with `fat32`.)

**Open files cannot be unlinked.** FAT has no inodes: a file is its entry.
So `unlink`, `rmdir`, and `rename` of an open file or directory on `/disk`
are `Busy`, including as a rename target. The RAM file system keeps its M11
semantics (an unlinked file lives on while open). Each pin is counted in a
table of at most 64 distinct nodes; a full table makes `open` return
`Busy`.

### Durability

**The clean flag.** Bit 27 of FAT entry 1 (`ClnShutBitMask`, as set by
Windows and `fsck.fat`) says the volume was cleanly unmounted.
- The first change after a mount or a sync clears it in every FAT copy and
  flushes the device. Only then does it write anything else.
- `sync` flushes the device. Then, if anything changed, it sets the flag
  and flushes again.
- At mount, a writable volume with the flag clear mounts **read-only (not
  cleanly unmounted)**. It stays readable, and a host repair (`fsck.fat`)
  or a rebuild is needed to write to it again. The kernel never guesses a
  repair.
- *Rejected: repairing at mount.* It is unbounded work in the boot path,
  and it would mean deciding which of two cross-linked files to keep.

**When data is durable.** "Durable" means flushed from the device's write
cache.
- **`sync(handle)`** (syscall 19, new): any `File` or `Directory` handle
  with `WRITE` as authority. It syncs every mounted volume, which on the
  RAM file system is a no-op. It returns `Io` if the device failed, now or
  since the last sync.
- **The last close of a written open-file description** syncs the volume
  holding it. A description is written if a `write`, `truncate`,
  `O_CREATE`, or `O_TRUNCATE` went through it. A failure here cannot be
  returned (handle close has no error path for it), so it is printed on
  the console (`objects: sync on close failed: Io`). Programs that need to
  know call `sync` first.
- **Every namespace change on the disk** (`mkdir`, `unlink`, `rmdir`,
  `rename`) is synced before its syscall returns, and the sync's error is
  the syscall's error.
- **The kernel shell's `reboot`** syncs first. If that fails, it says so
  and reboots anyway; the next boot then mounts the volume read-only.
- **After `write` returns** (without a sync or close), the bytes are on the
  device but perhaps only in its cache, and the volume is marked unclean.
  A program can rely on them reading back, but not on them surviving power
  loss.

The volume is unclean only while a written file is open, or after a
failure. `sh`'s tools close everything, so after any `sh` command
completes, the disk is clean.

### Failures

- **Partial writes.** There are none at the syscall level: every space
  check comes before the first change.
- **Disk full.** `NoSpace` (12), with nothing changed. The volume stays
  writable, and deleting a file gives its space back.
- **Device failures** (a write or flush fails or times out):
  - the operation returns `Io`;
  - the volume becomes **degraded**: every later change and every `sync`
    returns `Io`, so it is never marked clean;
  - reads continue.
  An operation that fails on the device or on corrupt metadata after it
  changed anything also degrades the volume, since it may have stopped
  halfway. A failure before its first change (a lookup, the chain check, a
  read) leaves the volume writable. A device failure while the volume is
  dirty therefore always leads to a read-only mount next time.
- **Corrupt metadata.** As in M14, `Corrupted` (17). A file whose chain
  does not match its size cannot be written, truncated, or deleted, and
  nothing is freed.
- **Unclean shutdown** (power loss, a kernel panic, or QEMU killed) while
  the volume is dirty: the next mount is read-only. What a crash can leave,
  by the orders above:
  - a chain longer than its file's size (a crash during an extend or
    shrink), which `Corrupted` refuses to read;
  - lost clusters (a crash during a delete or a free);
  - an orphaned long-name entry, which readers ignore;
  - during a rename, the old and new names both naming the file (a
    cross-link, until repaired).
  These are why such a volume is not written again until repaired.
- **The structural check** (`Fat32::check`, run by `mkfatdisk --check` on
  the host and by the tests in the kernel) verifies:
  - every chain against its entry;
  - no cluster in two chains (cross-links);
  - `.` and `..`;
  - no lost clusters (counted);
  - both FAT copies equal;
  - and it reports the clean flag.

### Harness and tools

- **Data disks:**
  - `fat-rw`: a fresh, writable FAT32 volume.
  - `fat-full`: the same volume with a filler file, leaving exactly 64
    free clusters (`mkfatdisk --nearly-full`).
  - `keep`: a later boot of the same image.
  - The shared read-only `fat` image stays for `fat` and `disk`.
- **Multi-boot cases:** `fat-write` and `persist` boot two or more times in
  sequence against one image, never regenerated between boots. Between
  boots, the host inspects that image: it runs `--list` and `--check`.
- **The firmware's variable store.** Every boot gets a fresh copy of the
  UEFI variable-store template (`OVMF_VARS`, found beside the code image).
  Without one, OVMF keeps its variables in an `NvVars` file on the first
  writable FAT volume it finds. With the data disk writable, that was the
  data disk: the firmware wrote to it before the kernel booted.
- **New `sh` tools:** `rm`, `rmdir`, and `sync`.
- **`tools/run-qemu.sh`** now attaches a fresh writable volume, or, with
  `--keep-disk`, the one from the previous run.

## Consequences

- **What is now true:** the data disk is written only by the kernel (D5).
  The kernel orders its writes and marks the volume unclean while it
  changes, and a failure leaves a volume that is readable and refuses
  writes.
- **Not crash-atomic.** FAT32 is a bootstrap format (BUILD_SPEC planning
  notes), and nothing here is claimed to survive power loss mid-operation.
  The guarantee is only that such a volume is detected and never written
  again without repair.
- **Cost:**
  - The first change after a sync costs two FAT-sector writes (two copies),
    an FSInfo write, and a flush. A sync costs two more writes and two
    flushes.
  - So each `sh` command that changes the disk pays both, about eight
    requests beyond its own.
  - Counting free space costs one FAT pass (536 sectors) per mount, at the
    first allocation.
- **Limits:**
  - one writer at a time (the `FS` lock);
  - no timestamps;
  - no repair;
  - no `fsck` in the kernel;
  - no partition tables.
