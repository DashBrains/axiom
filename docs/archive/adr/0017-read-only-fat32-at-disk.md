# ADR 0017: A read-only FAT32 volume mounted at `/disk`

- Status: accepted (M14); M15 made the volume writable
  ([ADR 0018](0018-fat32-writes-and-durability.md))
- Date: 2026-10-01

## Context

M13 gave kernel code a block device; M14 puts a file system on it that
M12's tools can read through `sh`. Until M14, the kernel had exactly one
file system: `File` and `Directory` objects held a `NodeId` into the global
`RamFs`, and `FileSystem` operations could not report a device failure.
M15 adds writes and persistence, and M16 an editor, so the name and case
policy decided here outlives this milestone.

## Decision

**Volume layout: a whole-disk FAT32 volume** (the boot sector at sector 0).
- No partition table is parsed. The disk is disposable and repository-built,
  so a partition table would add parsing without adding anything to test.
- Host tools read whole-disk FAT images directly (`mtools`, loop mounts,
  `hdiutil`, and the `fatfs` crate).
- *Rejected: MBR or GPT.* They would be needed for real hardware or a
  shared disk, both out of scope.

**Reaching it: one fixed mount point, `/disk`** (`vfs::Mounted`).
- **How it works:** the RAM root gets an empty `disk` directory. The
  composite `Mounted<RamFs, Fat32<…>>` is itself a `vfs::FileSystem`;
  looking up the mount point yields the volume's root instead.
- **Volume identity:** the composite tags every node ID with its volume in
  the top byte. `NodeId` widened from 32 to 64 bits; backends keep the top
  byte zero. Open-file descriptions, directory handles, and program loading
  (`loader::read_program`) therefore carry the volume without any change
  to the object model or the ABI.
- **No new ABI convention:** M12's tools work unchanged, since `sh` passes
  one base directory (the RAM root) and `/disk/...` resolves beneath it.
  A `/disk` directory handle confines paths beneath it like any other
  (V1).
- **The mount point is fixed:** it stays pinned and cannot be removed
  (`Busy`), renamed (`Busy`), or replaced (`AlreadyExists`).
- **Nothing moves between volumes:** a rename across them is
  `Unsupported`.
- *Rejected: a separate root `Directory` handle for the volume.* It keeps
  each file system its own capability. But `sh` and the kernel shell would
  need a third grant or a base-directory switch, which changes ADR 0015's
  conventions for no M14 benefit. The composite can be replaced by real
  mounts later.

**The backend** (`system/filesystem/fat32`, `no_std`, host-tested,
read-only).
- **Mount validation:** the boot signature and jump; 512-byte sectors; a
  power-of-two cluster of at most 64 sectors; 1–2 FATs; no FAT12/16
  fields; at least 65,525 clusters; a volume that fits the disk; a FAT
  large enough for every cluster; an in-range root cluster; version 0.0
  and an existing active FAT.
- **Node IDs:** a node is its directory entry's location (`sector << 4 |
  slot`), and the root is 0. The volume cannot change underneath, so IDs
  never go stale and no node table is needed.
- **FAT entries:** each one is classified. End-of-chain values end it; an
  in-range cluster continues it; free (0), reserved (1), bad
  (`0x0FFFFFF7`), and out-of-range values are `Corrupted`.
- **File chains:** before any of a file's data is returned (at open, or
  the first read), its whole chain is checked. It must have exactly
  `ceil(size / cluster)` clusters and then end, which catches loops,
  truncation, and over-long chains. Sizes beyond the volume are
  `Corrupted`.
- **Directory chains:** bounded at 4,096 slots (128 KiB). FAT allows
  65,536, but `readdir` is by index, so listing cost grows with the square
  of the size. Larger (or looping) directories are `Corrupted`.
- **No stray I/O:** a sector is read only if it lies inside the volume, and
  a data cluster only if it is within the cluster count.

**Names and case.**
- A valid VFAT long name is shown if it fits the VFS's 64-byte name limit.
  Valid means: a complete sequence, a matching checksum, valid UTF-16, and
  a valid VFS name.
- Otherwise the 8.3 name is shown, lowercased where the NT case flags
  (`0x08` base, `0x10` extension) say so.
- **Over-long names are reached by alias:** a long name over 64 bytes is
  reachable through its 8.3 alias (for example `A-NAME~1.TXT`), not hidden.
- **Hidden entries:** those with neither a valid long name nor a printable
  ASCII short name (for example OEM code-page bytes). Volume labels and the
  `.`/`..` entries are also hidden.
- **Case:** lookup on the volume ignores ASCII case, as FAT does, so
  `/disk/HELLO.TXT` opens `hello.txt`. The RAM file system stays
  case-sensitive, including the `disk` mount point itself. Directory
  listings come in disk order, not sorted.
- **M15 consequence:** names it creates must survive the round trip. A name
  that is not an upper-case 8.3 name needs a long-name entry (as `fatfs`
  writes for every name), so the host sees the exact case.

**Errors (ABI, frozen by rule 9).**
- `Io = 16`: the device failed or timed out. Every block-layer failure maps
  to it.
- `Corrupted = 17`: on-disk metadata failed validation.

Both fail only the operation; the namespace and other files stay usable.
Every mutating operation on the volume is `Unsupported`.

**Block access and cost.**
- **Locking:** the backend reads through `devices::block` while `FS` is
  held. The lock order is `FS`, then `BLOCK`, and the block layer never
  takes `FS`.
- **Caching:** a 16-sector cache (8 KiB, on the heap, allocated at mount)
  holds FAT and directory sectors, and a cursor remembers the last position
  in a chain. File data is read directly: whole sectors straight into the
  caller's buffer, partial ones through a one-sector bounce buffer.
- **Worst case, `read` syscall (at most 1,024 bytes):**
  - up to 3 data requests;
  - plus the entry's sector;
  - plus the FAT sectors between the cursor and the offset (one per 128
    clusters walked; none for sequential reads after the first), or, for
    a file's first read, its whole chain (validation).

  The `fat` case measured at most 3 block requests per sequential
  1,000-byte read.
- **Other operations:** `lookup`, `stat`, and `readdir` on a directory read
  at most its 256 sectors.
- **Latency:** every request can take up to 1 s on a failing device (D4),
  and the kernel is not preempted meanwhile (S1).

**The test volume** (`tools/mkfatdisk`, built with `fatfs` without
`chrono`).
- **Deterministic:** every timestamp is a fixed 2026-01-01 and the volume ID
  is fixed, so two builds are byte-identical (host-tested).
- **Contents:** described once in `mkdatadisk::fat` (`no_std`), which the
  kernel's `fat` case reads too:
  - small files, an empty file, a 196-cluster file, a fragmented file, an
    over-long name, nested directories, and `bin/hello`;
  - 34 MiB in total: 68,552 clusters of 512 bytes.
- **Host inspection:** `mkfatdisk --list` lists the image through `fatfs`,
  independently of the kernel's parser. The host tests also cross-check
  every fixture file between `fatfs` and `fat32`.
- **Attachment:** the runners attach the volume read-only (`readonly=on`,
  so the device offers `VIRTIO_BLK_F_RO`). It is built once per test run
  and shared by every case except `block` and `shell`, which keep the
  writable M13 fixture.

## Consequences

- Files written in `/disk` must wait for M15; until then the volume cannot
  change, so cached metadata never goes stale. M15 must invalidate the
  cache, the cursor, and the validated-chain memo on writes.
- **Not checked:** cross-linked chains (two files sharing clusters) are not
  detected; on a read-only volume they cost wrong content, never memory
  safety. Free-space accounting (FSInfo) and the second FAT are ignored.
- **Limits:** one mounted volume, at a fixed point; no general mounts,
  partitions, or the boot volume; directories of at most 4,096 slots;
  512-byte sectors only.
