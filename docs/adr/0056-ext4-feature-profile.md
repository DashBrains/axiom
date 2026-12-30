# ADR 0056: ext4 feature profile and reader

- Status: accepted
- Date: 2026-12-29

## Decision and scope

Axiom reads ext4 with a `no_std` library of its own. The library opens a volume only if it knows
every incompatible feature and the volume needs no recovery. It checks every metadata checksum that
it relies on and limits the work of each call. It writes nothing.

| Part | State |
| --- | --- |
| Feature table, reader, `mkext4` test tool, fixtures, fuzz test | Decided here and built |
| Allocation, writes, journal replay and commit, orphan files | Later write record |
| Service, paths, permission checks, mapping of errors to the kernel ABI | Later filesystem service |
| Formatting a disk on a running system | Later. `mkext4` is a host tool. |

[ADR 0036](0036-file-authority-and-storage.md) chose ext4 and asked for this profile. The durability
contract that it also asks for belongs to the write record.

Letters in brackets name a page under "Sources". Field offsets come from those pages. This record
repeats an offset only where a page is wrong, silent, or easy to misread. `bs` is the block size,
`le32` and `le64` are little-endian integers, and every range `a..b` excludes `b`.

## The profile that Axiom creates

| Item | Value |
| --- | --- |
| Compatible features | `0x0000000c`: `has_journal`, `ext_attr` |
| Incompatible features | `0x000002c2`: `filetype`, `extent`, `64bit`, `flex_bg` |
| Read-only compatible features | `0x0000046b`: `sparse_super`, `large_file`, `huge_file`, `dir_nlink`, `extra_isize`, `metadata_csum` |
| Block, inode, group descriptor | 4096, 256, and 64 bytes. Extra inode size 32, as minimum and as wish. |
| Groups | 32,768 blocks each, 16 groups in a flexible group |
| Journal | Internal, inode 8. The write record chooses its size and features. |
| Checksums | CRC32C, without a seed on the superblock and seeded from the UUID elsewhere |
| Revision, creator | 1, and 0 for the Linux field layout |
| First inode that is not reserved | 11. It holds `lost+found`. |
| Error policy, mount options | Read-only on errors, `user_xattr`, `acl` |

This is the Ubuntu 24.04 default without `resize_inode`, which needs a block-mapped file, and
`dir_index`, which needs a name hash that the published format does not define.

## Feature table

The last column names a condition for a later writable profile. It is not a permission. "Veto" means
that a set bit rules out writing. The write record names its own exact list and checks the whole
combination, with an internal journal, `metadata_csum`, and a clean volume as the least demands.

### Compatible features

| Bit | Feature | Reader | Condition for writes |
| --- | --- | --- | --- |
| `0x1` | `dir_prealloc` | Ignored | None |
| `0x2` | `imagic_inodes` | Ignored. The inode flag is handled per inode. | Veto |
| `0x4` | `has_journal` | Supported. The journal is not opened. | Required |
| `0x8` | `ext_attr` | Supported | None |
| `0x10` | `resize_inode` | Ignored. Inode 7 is hidden. | Support for the reserved blocks |
| `0x20` | `dir_index` | Supported through a scan | Support for indexed directories |
| `0x40`, `0x80`, `0x100` | `lazy_bg`, exclude inode, exclude bitmap | Ignored | Veto |
| `0x200` | `sparse_super2` | Supported. It names the backup groups. | Veto |
| `0x400` | `fast_commit` | Ignored on a clean volume | Veto |
| `0x800` | `stable_inodes` | Ignored | None |
| `0x1000` | `orphan_file` | Accepted on a clean volume. The file is hidden. | Support for the orphan file |
| Others | Unknown | Ignored, as the format allows [S] | Veto |

### Incompatible features

| Bit | Feature | Reader |
| --- | --- | --- |
| `0x2`, `0x40` | `filetype`, `extent` | Required. A clear bit is `Unsupported`. |
| `0x4` | `needs_recovery` | `NeedsRecovery` |
| `0x80` | `64bit` | Supported, on or off |
| `0x200` | `flex_bg` | Supported, on or off |
| `0x2000` | `metadata_csum_seed` | Supported. Without `metadata_csum` it is `Corrupted`. |
| `0x1`, `0x8`, `0x10`, `0x100` | Compression, `journal_dev`, `meta_bg`, `mmp` | `Unsupported` |
| `0x400`, `0x1000`, `0x4000` | `ea_inode`, `dirdata`, `large_dir` | `Unsupported` |
| `0x8000`, `0x10000`, `0x20000` | `inline_data`, `encrypt`, `casefold` | `Unsupported` |
| Others | Unknown, with `0x20` and `0x800` | `Unsupported`, as the format demands [S] |

### Read-only compatible features

| Bit | Feature | Reader | Condition for writes |
| --- | --- | --- | --- |
| `0x1` | `sparse_super` | Supported. It selects the backup groups. | None |
| `0x2`, `0x8` | `large_file`, `huge_file` | Supported | None |
| `0x4`, `0x80`, `0x800` | `btree_dir`, `has_snapshot`, `replica` | Ignored | Veto |
| `0x10` | `gdt_csum` (`uninit_bg`) | Supported, CRC16 checked. With `metadata_csum` it is `Corrupted`. | Veto |
| `0x20` | `dir_nlink` | Supported. Link count 1 on a directory means "not known". | None |
| `0x40` | `extra_isize` | Supported | None |
| `0x100`, `0x2000` | `quota`, `project` | Supported. Quota files are hidden. | Veto |
| `0x200` | `bigalloc` | `Unsupported`. The pages on it disagree [S] [B]. | Veto |
| `0x400` | `metadata_csum` | Supported and checked | Required |
| `0x1000`, `0x4000` | `read-only`, `shared_blocks` | Ignored | Veto |
| `0x8000` | `verity` | Supported. A verity file is refused per inode. | Veto |
| `0x10000` | `orphan_present` | `NeedsRecovery` | Veto |
| Others | Unknown | Ignored, as the format allows a reader [S] | Veto |

The book lacks `stable_inodes` and `shared_blocks`. `dumpe2fs` 1.47.0 names them.

The reader opens clean volumes that were made with the tested formatter defaults: Ubuntu 24.04
(e2fsprogs 1.47.0), and Ubuntu 26.04 and Debian 13 (1.47.2), which add `metadata_csum_seed` and
`orphan_file`. ext2 and ext3 volumes lack `extent` and are refused.

## Mount

Mount runs these checks in this order. The first failure is the result.

| Step | Check | Error |
| ---: | --- | --- |
| 1 | Allocate the block memory | `OutOfMemory` |
| 2 | Device of at least 4 KiB, then one read of 4 KiB at offset 0 | `TooSmall`, `Device` |
| 3 | Magic `0xEF53` in the superblock at byte 1024 | `NotExt4` |
| 4 | Revision 1, creator 0 | `Unsupported` |
| 5 | With `metadata_csum`: checksum type 1, then the superblock checksum | `Corrupted` |
| 6 | Features that are missing or refused | `Unsupported` |
| 7 | `metadata_csum_seed` without `metadata_csum`, `gdt_csum` with it | `Corrupted` |
| 8 | Geometry, in the next table | `Unsupported` for a size outside the profile, else `Corrupted` |
| 9 | `needs_recovery`, `orphan_present`, `s_last_orphan` not 0, or state bit `0x4` | `NeedsRecovery` |
| 10 | State bit `0x2` | `HasErrors` |
| 11 | State bit `0x1` clear | `NotClean` |
| 12 | Inode 2 passes "Inodes" and is a directory | As for the inode, with a missing inode as `Corrupted` |

No option skips a step, and the reader tries no backup superblock. `Volume::inspect` runs steps 1 to
8 and reports the health of steps 9 to 11 as data, so a tool can still name a volume that needs
recovery. The volume must not change while it is mounted.

The reader does not open the journal, since a zero start field does not prove that it is clean. [J]
It accepts an external journal, where `has_journal` is set and the journal inode is 0.

### Geometry

All sums and products are checked. A value becomes an index only after its check.

| Item | Accepted |
| --- | --- |
| Block size | `s_log_block_size` 0 to 2, checked before the shift, for 1, 2, or 4 KiB. Else `Unsupported`. |
| Clusters | Cluster size and clusters per group equal the block values |
| First data block | 1 with 1 KiB blocks, else 0 |
| Block count | Above the first data block. Count times `bs` at most the device size. The high half is used only with `64bit`. |
| Blocks per group | 256 to 8 × `bs`, a multiple of 8 |
| Inode size | A power of two from 128 to `bs`. Else `Unsupported`. |
| Inodes per group | 1 to 8 × `bs`, a multiple of 8 and of `bs` / inode size |
| Groups | Blocks from the first data block on, divided by blocks per group, rounded up. It fits `u32`. |
| Inode count | Groups × inodes per group, in `u32` |
| First inode that is not reserved | 11 to the inode count |
| Extra inode size | With `extra_isize`, the minimum is at most the inode size less 128 |
| Descriptor size | With `64bit`, 64. Else `Unsupported`. Without `64bit` it is 32, and the field is ignored, because `mke2fs` writes 0. |
| Descriptor table | From the block after the superblock. With its reserved blocks it ends inside group 0. |

The last row limits a volume to 256 TiB with 4 KiB blocks, since `meta_bg` is refused.

Fixed metadata is the superblock, the descriptor table, and the reserved table blocks at the start
of group 0 and of each backup group. Backup groups are 0, 1, and powers of 3, 5, and 7 with
`sparse_super`, the two groups in `s_backup_bgs` with `sparse_super2`, and all groups otherwise.
`sparse_super2` takes precedence.

A descriptor is checked when it is used. The inode table has inodes per group × inode size / `bs`
blocks. It and both bitmaps lie inside the volume, outside fixed metadata, and apart from each
other. Without `flex_bg` they lie inside their own group. `bg_itable_unused` is at most the inodes
per group. High halves exist only in 64-byte descriptors.

## Checksums

CRC32C here is the raw form. It starts from all bits set or from the seed, and the end is not
inverted. The seed is `s_checksum_seed` with `metadata_csum_seed`, else the CRC32C of the UUID from
all bits set. The inode seed continues the seed with `le32(inode number)` and `le32(generation)`.
The checksum field itself counts as zero where it lies in the input.

| Structure | Start | Input | Compared |
| --- | --- | --- | --- |
| Superblock | All bits set | Bytes `0..0x3FC` | 32 bits |
| Group descriptor | Seed | `le32(group)`, then the whole descriptor | Low 16 bits |
| Inode bitmap | Seed | Inodes per group / 8 bytes, no group number | 32 bits, or 16 with 32-byte descriptors |
| Inode | Inode seed | The whole inode record, both checksum fields zero | 32 bits, or 16 if the inode has 128 bytes or an extra size below 4 |
| Extent block | Inode seed | `0..12 + 12 × eh_max` | 32 bits, stored right after the input. That is byte 2040 with 2 KiB blocks. |
| Directory leaf | Inode seed | `0..bs - 12` | 32 bits in the last 4 bytes |
| Index root or interior block | Inode seed | The block up to and with `count` entries, then the 8-byte tail | 32 bits in the last 4 bytes of the tail |
| Attribute block | Seed | `le64(physical block)`, then the whole block | 32 bits |
| Descriptor with `gdt_csum` | CRC16, polynomial `0xA001` reflected, start `0xFFFF` | UUID, `le32(group)`, descriptor bytes `0..0x1E`, then `0x20..64` if they exist | 16 bits |

A mismatch is always `Corrupted`. A directory block without its tail is `Corrupted` too when
`metadata_csum` is set. A valid checksum proves nothing about the author, so every other check also
runs. ext4 has no checksum for file data. The pages disagree on the group number for bitmaps [G]
[C], and real images do not include it. The block bitmap is never read.

## Inodes

`inode(number)` works in this order. Any other failed check is `Corrupted`.

1. The number is from 1 to the inode count and not hidden, else `NotFound`. Hidden are 1, 3 to the
   last reserved inode, the journal inode with `has_journal`, the orphan file with `orphan_file`,
   the user and group quota inodes with `quota`, and the project quota inode with `project`.
2. The group descriptor passes. Only with `metadata_csum` or `gdt_csum`, a group marked
   `INODE_UNINIT` or a place in the last `bg_itable_unused` inodes gives `NotFound`.
3. The bit in the inode bitmap is set, else `NotFound`. The bitmap's checksum is checked first.
4. The inode checksum passes, the type in the mode is known, and the link count is not 0.
5. The size and extra fields pass the tables below.
6. The attributes pass "Attributes", because the inode reports whether it has an access list.

| Field | Rule |
| --- | --- |
| Size | A regular file has at most 2^32 blocks and always uses the high half, also without `large_file`. The high half is 0 for all other types. |
| Block count (`i_blocks`) | Used only to find fast symbolic links. Units of 512 bytes, or of `bs` if `huge_file` and the inode flag `0x40000` are both set. The high half counts only with `huge_file`. |
| Extra size | Exists only if inodes are larger than 128 bytes. A multiple of 4, and 128 plus it is at most the inode size. 0 means no extra field and no attributes in the inode. |
| Extra fields | Read only if the extra size covers them: high checksum half 4, change time 8, modification time 12, access time 16, creation time 20, extra creation time 24 bytes |
| Time | Seconds are the signed low word plus (extra & 3) × 2^32. Nanoseconds are extra >> 2, and 1,000,000,000 or more is `Corrupted`. Creation time is optional. |
| Owner and group | 32 bits, from both halves |
| Device | First block word `w` not 0: major `(w >> 8) & 0xff`, minor `w & 0xff`. Else second word: major `(w >> 8) & 0xfff`, minor `(w & 0xff) \| ((w >> 12) & 0xfff00)`. |

The device layouts are missing in the book and come from test images. Modes and owners are plain
data. The library checks no permission, and user 0 of a volume is nobody special in Axiom.

### Inode flags

| Class | Flags | Effect |
| --- | --- | --- |
| Selects a parser | `INDEX` `0x1000`, `HUGE_FILE` `0x40000`, `EXTENTS` `0x80000` | See the sections named after them |
| Ignored | `SECRM` `0x1`, `UNRM` `0x2`, `SYNC` `0x8`, `IMMUTABLE` `0x10`, `APPEND` `0x20`, `NODUMP` `0x40`, `NOATIME` `0x80`, `NOCOMPR` `0x400`, `JOURNAL_DATA` `0x4000`, `NOTAIL` `0x8000`, `DIRSYNC` `0x10000`, `TOPDIR` `0x20000`, `EOFBLOCKS` `0x400000`, `PROJINHERIT` `0x20000000` | None. They concern writes or other systems. |
| Refuses content | `COMPR` `0x4`, `DIRTY` `0x100`, `COMPRBLK` `0x200`, `ENCRYPT` `0x800`, `IMAGIC` `0x2000`, `VERITY` `0x100000`, `EA_INODE` `0x200000`, `SNAPFILE` `0x1000000`, `0x4000000`, `0x8000000`, `INLINE_DATA` `0x10000000`, `CASEFOLD` `0x40000000`, and all others | See below |

For an inode in the last class, `inode()` still returns type, mode, owner, size, links, and times,
and it reports the access lists as unknown. Its data, entries, link target, and attributes give
`Unsupported`. A regular file or directory without `EXTENTS` is block-mapped. Its metadata and
attributes can be read, and its content gives `Unsupported`.

## Extents

The root is in the inode and has room for 4 entries. All values below are checked in every node.

| Value | Rule |
| --- | --- |
| Magic | `0xF30A` |
| Maximum | 1 to 4 in the root. In a block 1 to (`bs` - 12) / 12, or (`bs` - 16) / 12 with `metadata_csum`. |
| Entries | At most the maximum. At least 1, except in a depth 0 root of a regular file. |
| Depth | At most 5 in the root. Each child has exactly one less than its parent. |
| Order | Rising logical starts without overlap, inside the range that the parent gives. That range ends at the next key, or where the parent's range ends. |
| Length | 0 is `Corrupted`. 1 to 32,768 is initialized. 32,769 to 65,535 is unwritten, with 32,768 subtracted. |
| Logical range | Ends at most at block 2^32, computed in 64 bits |
| Physical range, child block | Composed from both halves, then wholly inside the volume and outside fixed metadata |

A lookup is a loop and reads at most 5 external nodes. `read` ends at the file size, so blocks that
were allocated beyond it do not appear. Holes and unwritten extents read as zeros without device
access. In a directory or a symbolic link they are `Corrupted`.

## Directories

The size is a whole number of blocks, at least one, and below 4 GiB. The upper limit is Axiom's
choice. The reader scans logical blocks in rising order. It never follows an index, so an index that
points in a circle has no effect.

| Block | When | Checks |
| --- | --- | --- |
| Index root | Block 0 of an inode with `INDEX` | `.` with record length 12, `..` with record length `bs` - 12, both with the numbers and types of a leaf's first two records. At `0x18`: 4 zero bytes, a hash version that is ignored, length 8, levels 0 or 1, flags 0. Entries start at `0x20`. It yields `.` and `..` only. |
| Interior index block | Levels are 1 and the root lists this logical block | Inode 0, record length `bs`, name length 0. Entries start at `0x8`. It yields nothing. |
| Leaf | Every other block | Records, in the next table |

An entry of an index has 8 bytes. The first one holds the limit (16 bits), the count (16 bits), and
the first child block, so child blocks lie at `0xC` and `0x14` in an interior block. The book gives
`0xE` for the first. The limit is at most (`bs` - start) / 8, and one less with `metadata_csum`. The
count is from 1 to the limit. Each used child is a block from 1 on inside the directory. The
checksum tail is at start + 8 × limit.

Only the root's list tells an interior block from an emptied leaf without checksums. Both start with
one unused record of `bs` bytes, and the leaf can hold old bytes behind it.

| Leaf item | Rule |
| --- | --- |
| Every record | Length a multiple of 4, at least 8, inside the block |
| Unused record, inode 0 | Skipped. Its name and type can be old and are not read. |
| Live record | Name of 1 to 255 bytes, record length at least 8 plus the name rounded up to 4, type 1 to 7. Type 0 is `Corrupted`. |
| Inode number | 2, or one that is not hidden |
| Name | No `/` and no zero byte. `.` and `..` only as the first two records of block 0. |
| First two records | `.` with the directory's own number and type 2, then `..` with type 2 |
| End, with `metadata_csum` | Exactly at `bs` - 12. The tail has inode 0, record length 12, name length 0, type `0xDE`. |
| End, without it | Exactly at `bs` |

Names are bytes. Invalid UTF-8 and control characters are accepted, and names compare byte by byte.
`read_dir` returns `.` and `..`, and `lookup` finds them as ordinary names. `lookup` returns the
first match in scan order. The reader does not search for duplicate names. The type in an entry is a
hint, and the inode's own mode decides.

The current VFS allows 64 bytes of UTF-8 per name, so the library does not implement its trait.

## Symbolic links

| Case | Condition | Target |
| --- | --- | --- |
| Fast | `EXTENTS` clear, and the block count equals that of the attribute block alone | Size 1 to 59, from the 60 bytes of the block field |
| Extents | `EXTENTS` set | Size 1 to `bs`, from logical block 0. The upper limit is Axiom's choice. |
| Block-mapped | `EXTENTS` clear, and another block count | `Unsupported` |

The attribute block counts as 0 if there is none, else as `bs` / 512, or as 1 with block units. A
zero byte in the target or another size is `Corrupted`. The library never follows a link.

## Attributes

| Item | In the inode | In a block |
| --- | --- | --- |
| Place | Byte 128 plus the extra size | The 48-bit `i_file_acl`: 0 for none, else inside the volume and outside fixed metadata |
| Header | Magic `0xEA020000`. 0 means none. No room for 4 bytes also means none. | Same magic, reference count at least 1, one block, checksum |
| First entry | After the magic | Byte 32 |
| Value offsets count from | The first entry | The start of the block |
| End of values | End of the inode | End of the block |
| Order | Any | Strictly rising by prefix number, name length, name |

Entries follow each other at multiples of 4 and end with 4 zero bytes, all inside the area. The
value inode field is 0. A value of 0 bytes is valid, and its offset is ignored. Any other value lies
wholly behind the 4 zero bytes. Values can share bytes. A name can be empty with prefix 2, 3, and 8
only. The same prefix and name twice, also across both places, is `Corrupted`. The entry hash is not
checked, because the reader does not use it.

Names are a prefix number and bytes, and unknown prefixes are listed. Prefix 2 with an empty name is
the access list, and prefix 3 with an empty name is the default access list. The inode reports each
of them as present, absent, or unknown. The library returns their raw bytes and does not apply them.
A service that decides from mode bits must honor an access list or refuse access.

## The library

The package is `ext4`, at `system/filesystem/ext4`. It has no unsafe code, `indexing_slicing` and
`string_slice` as crate lints, and no dependency on the kernel, the ABI, the VFS, or a clock.

```rust
pub struct DeviceError;

pub trait BlockRead {
    fn size(&self) -> u64;
    fn read(&mut self, offset: u64, buffer: &mut [u8]) -> Result<(), DeviceError>;
}

impl<D: BlockRead> Volume<D> {
    pub fn inspect(device: &mut D) -> Result<VolumeInfo, MountError>;
    pub fn mount(device: D) -> Result<Self, MountError>;
    pub fn info(&self) -> &VolumeInfo;
    pub fn root(&mut self) -> Result<Inode, Error>;
    pub fn inode(&mut self, number: InodeNumber) -> Result<Inode, Error>;
    pub fn inode_checked(&mut self, id: InodeId) -> Result<Inode, Error>;
    pub fn lookup(&mut self, query: LookupQuery<'_>) -> Result<Lookup, Error>;
    pub fn read_dir(&mut self, dir: &Inode, from: DirPosition) -> Result<DirStep, Error>;
    pub fn read(&mut self, at: ReadAt<'_>, buffer: &mut [u8]) -> Result<usize, Error>;
    pub fn read_link(&mut self, link: &Inode, buffer: &mut [u8]) -> Result<usize, Error>;
    pub fn attribute(&mut self, at: AttributeAt<'_>, value: &mut [u8])
        -> Result<AttributeStep, Error>;
}

pub struct LookupQuery<'a> { pub dir: &'a Inode, pub name: &'a [u8], pub from: DirPosition }
pub struct ReadAt<'a> { pub file: &'a Inode, pub offset: u64 }
pub struct AttributeAt<'a> { pub inode: &'a Inode, pub at: AttributePosition }

pub enum Lookup { Found(DirEntry), More(DirPosition), NotFound }
pub enum DirStep { Entry { entry: DirEntry, next: DirPosition }, More(DirPosition), End }
pub enum AttributeStep {
    Entry { name: AttributeName, value_len: usize, next: AttributePosition },
    End,
}

pub enum MountError {
    OutOfMemory, TooSmall, Device, NotExt4, Unsupported(Unsupported), Corrupted(Corruption),
    NeedsRecovery, HasErrors, NotClean,
}
pub enum Error {
    Device, Corrupted(Corruption), Unsupported(Unsupported), NotFound, NotDirectory, NotFile,
    NotSymlink, InvalidName, InvalidPosition, WrongVolume, BufferTooSmall { needed: usize },
}
```

Private names can change during the work. The rules below are the contract.

| Item | Rule |
| --- | --- |
| `BlockRead` | After the first 4 KiB, each call asks for exactly one filesystem block at a multiple of `bs`. The adapter converts this to sectors. It returns or fails within its own request deadline. |
| `VolumeInfo` | UUID, label bytes, block size, block and inode counts, the three feature words, whether metadata is checksummed, and the health: clean, needs recovery, has errors, or not clean |
| `InodeNumber`, `InodeId` | An entry on disk has only a number. `InodeId` adds the generation. `inode_checked` gives `NotFound` if the generation differs. The e2fsprogs programs write generation 0, so it cannot detect every reuse. |
| `Inode` | A checked copy of the inode. It and all positions carry the tag of their mount, a number from a static counter. Another mount gives `WrongVolume`. |
| `DirEntry` | Inode number, type hint, and the name in a fixed value of 255 bytes |
| `DirPosition` | The directory's `InodeId` and a byte offset. A service can store the offset and build the position again from an `Inode`. The reader walks the block's records from their start to it. An offset beyond the size, between records, or for another directory is `InvalidPosition`. |
| `AttributePosition` | Opaque, for one inode of one mount. Another mount gives `WrongVolume`. Another inode of the same mount gives `InvalidPosition`. |
| `lookup` | An empty name, one above 255 bytes, or one with `/` or a zero byte is `InvalidName`, before any read |
| `read` | 0 means the end of the file or an empty buffer. A short count is normal. |
| `read_link` | The whole target, or `BufferTooSmall` with nothing copied |
| `attribute` | Copies the value only if the buffer holds all of it. Otherwise the caller sees the length and asks again at the same position. |
| Any error | The buffer has no valid content, the volume stays usable, and the same call can be repeated. A failed read leaves its cache slot empty. |
| Error values | `Unsupported` names the feature word and bits, the size, the revision, the creator, or the inode flags. `Corruption` names the structure and its block or inode number. Neither has text from the disk. Both error types implement `Display` and `Error`. |

### Memory and work

| Limit | Value |
| --- | --- |
| Heap | One fallible allocation of 68 KiB at mount, for 16 cached blocks and one spare block. `inspect` uses 4 KiB. No allocation follows, and no block is on the stack. |
| Cache | Metadata only. A slot records the block, the kind of structure, and the owner for whom its checksum passed. Another kind or owner checks again. Records that share a block, such as inodes and descriptors, are checked at each use. |
| File data | Whole blocks go to the caller's buffer, partial blocks through the spare block |
| Mount | One read of 4 KiB and at most 4 blocks |
| Metadata per call | 64 block visits, and a visit to a cached block counts |
| File data per call | 64 logical blocks, with holes and unwritten blocks |

A call starts a unit of work only if the unit's largest cost fits what is left. `D` is the depth of
the inode's extent tree, at most 5.

| Unit | Largest cost in visits |
| --- | --- |
| `inode` | 4: descriptor, inode bitmap, inode table, attribute block |
| One directory block | `D` + 1, or 2 × (`D` + 1) with `INDEX`, because the root is visited again |
| One extent of a file | `D` |
| `read_link` | `D` + 1 |
| `attribute` | 2: inode table, attribute block |

So every call makes progress. `lookup` and `read_dir` return `More` when the budget ends, also if
they met no live entry. The number 64 is a first choice that has not been measured.

Parsers are functions from bytes to checked values and know no device. The write record can use
them, the geometry, and the seed, and it defines its own trait, encoders, and cache for writes.

`crc` 3.4.0 computes CRC32C, without default features. It is under MIT or Apache-2.0 and already in
the lock file through `gpt`. The CRC16 is a short loop in the crate.

### Not detected

The reader does not see two files that claim one block, an extent into another group's bitmap or
inode table, wrong free or link counts, directory cycles, duplicate names, or an error noted only in
the journal. The write record must handle those that a write could spread.

## Test images

### `mkext4`

`tools/mkext4` is a host tool with a library. It writes the profile above with fixed UUID, seed, and
times, so the same arguments give the same bytes on every host. With 1 and 2 KiB blocks a group has
8,192 and 16,384 blocks. All else is equal.

| Set | Blocks | Content |
| --- | ---: | --- |
| `empty` | 2,048 | Root, `lost+found`, journal |
| `tree` | 2,048 | Files, an empty file, hard links, links of 59 and 60 bytes with and without an attribute block, special files, owners above 65,535, times before 1970 and after 2038 |
| `names` | 2,048 | 400 names of 1 to 255 bytes, invalid UTF-8, a newline, removed entries |
| `attributes` | 2,048 | Values in the inode and in a block, a value of 0 bytes, both access lists |
| `sparse` | 4,096 | A file above 4 GiB with holes, unwritten extents over old bytes, blocks beyond the file size, and 1,400 extents of one block, which need depth 2 at each block size |
| `groups` | 2 groups and 1,000 | Metadata of all groups in group 0, a backup in group 1, a short last group |

Each group has 128 inodes. No group is marked uninitialized. The journal is 1,024 blocks in one
extent, all written. Its first block has these big-endian fields, and all other bytes are 0. This is
what `mke2fs` 1.47.0 wrote.

| Offset | Value | Offset | Value |
| --- | --- | --- | --- |
| `0x00` magic | `0xC03B3998` | `0x18` first sequence | 1 |
| `0x04` type | 4, superblock version 2 | `0x1C` start | 0, empty |
| `0x0C` block size | `bs` | `0x24` to `0x2F` features | 0 |
| `0x10` length | 1,024 | `0x30` UUID | UUID of the volume |
| `0x14` first log block | 1 | `0x40` users | 1 |

The ext4 superblock copies the 15 block words of inode 8, then its high and low size, into
`s_jnl_blocks`, and sets `s_jnl_backup_type` to 1.

`mkext4` has its own encoders and does not use the `ext4` crate. Tests of `ext4` build images in
memory with its library, a development dependency, damage them, and repair the checksums to reach
the checks behind them. One more test uses a sparse device in memory with a descriptor, file data,
and an attribute block above block 2^32. No real tool checks that one.

### Check with the real tools

`tools/ext4-images.sh check` builds every set in each block size. Its last case is an image with one
wrong checksum, which must fail.

| Tool | Must show |
| --- | --- |
| `e2fsck -fn` | Status 0. It never repairs. |
| `dumpe2fs -h` | Exactly the features of the profile |
| `debugfs` | Inode number, generation, type, mode, owner, size, times, extents, attributes, and content of each file, equal to the list that `mkext4` writes |

The lists hold names and bytes as hexadecimal text. Files up to 1 MiB are compared whole. For larger
ones the script compares the extents, the size, and 4 KiB windows on both sides of each kind of
boundary. Images are sparse files and are removed after their check. The script fails if its
directory uses more than 256 MiB on disk.

It requires e2fsprogs 1.47.0 or later on Linux and uses the container below on macOS. Without either
it fails and says so. `tools/ci.sh ext4` runs it, with a limit of 5 minutes in CI. `tools/ci.sh all`
includes it, and `tools/ci.sh checks` does not, so that `checks` needs no Docker.

### Fixtures from the real tools

`tools/ext4-images.sh make` builds them for `linux/amd64` in `ubuntu:24.04`, pinned as
`sha256:2cdbdced2e493da98397988c0b9d4da21e8d4e4294a9bda51ee17d2df95e246a`. The image already has
e2fsprogs 1.47.0-2.4~exp1ubuntu4.1. No step needs a mount or privileges. The numbers below are those
of the final files.

| Fixture | Decoded | Records | File bytes | Purpose |
| --- | ---: | ---: | ---: | --- |
| `noble-4k` | 16 MiB | 70 | 12,357 | Ubuntu 24.04 default with the cases of `tree` and `attributes`, an all-hole file, and blocks beyond the file size. `debugfs` cannot create a socket. |
| `resolute-4k` | 16 MiB | 76 | 10,193 | Adds `metadata_csum_seed` and `orphan_file`, UUID changed later |
| `index-1k` | 16 MiB | 380 | 185,907 | Index with levels 1, 700 names, a file of extent depth 2 |
| `index-nocsum-1k` | 8 MiB | 218 | 176,741 | The same index without checksums, with an emptied leaf |
| `frag-2k` | 8 MiB | 45 | 7,279 | External extent block, unwritten extent over old bytes |
| `old-4k` | 8 MiB | 23 | 8,807 | No `metadata_csum`, no `64bit`, 128-byte inodes |
| `inode128-csum-4k` | 8 MiB | 32 | 9,019 | 16-bit checksums |
| `uninit-1k` | 24 MiB | 242 | 6,375 | `gdt_csum` in 3 groups |
| `odd-4k` | 8 MiB | 40 | 9,422 | A verity file and a block-mapped file |
| `dirty-4k` | 8 MiB | 41 | 9,423 | `needs_recovery`, one committed block in the journal |
| 10 superblocks | 4 KiB each | | 212 to 369 each | `bigalloc`, `meta_bg`, `mmp`, `ea_inode`, `large_dir`, `inline_data`, `encrypt`, `casefold`, ext3, `journal_dev` |

Together that is 438,876 bytes for 126 MB decoded. The committed set is
`system/filesystem/ext4/tests/images/`, with an index of source commands and SHA-256 sums and with
expected lists that the script writes from `debugfs`. The whole directory may have 1.5 MiB. A test
checks that limit and those in this table.

| Part of a fixture file, little-endian | Content | Limit |
| --- | --- | --- |
| Header, 32 bytes | `AXSPARSE`, version 1 (`u32`), record count (`u32`), decoded size (`u64`), 8 zero bytes | 64 MiB decoded, 1,024 records |
| Each record | Offset (`u64`), length (`u32`), bytes | Rising, no overlap, inside the decoded size |

A run ends at 16 or more zero bytes. The test serves missing bytes as zeros and never expands the
image. Host tests need no container.

`make` fills images from fixed `debugfs` command lists, since `mke2fs -d` copies times and order
from the host. It sets the superblock's write time, last check, and checksum, and the time in the
commit block of `dirty-4k`, where two trial builds differed. `E2FSPROGS_FAKE_TIME`, which is not in
the manual, fixes the other times. CI does not rebuild fixtures. An old one is never replaced to make
a test pass.

### Fuzz test

`system/filesystem/ext4/tests/fuzz.rs` runs as a test process of its own. It damages images of
`mkext4` and the fixtures through an overlay that copies only changed blocks.

| Item | Value |
| --- | --- |
| Seed | `0x4158494F4D455854`. A variable sets another seed and count for local runs. |
| Cases | 20,000, a constant. A debug build must need at most 30 seconds on the CI runner, else the number is lowered. It took 8 seconds on an Apple M2 Pro and 10 seconds on the CI runner. |
| Limits per case | 64 inodes, 256 calls, 1 MiB of data, 4,096 block visits |
| Watchdog | Ends the process with a failure after 120 seconds and names the case |
| Changes | A known field set to 0, 1, its limit, one more, or all bits. Random bits. One block copied over another. A shorter device. Three of four cases get correct checksums again if the damaged structure has one, which is a little over half of all cases. |
| Must hold | No panic or overflow, no read outside the device, no call above its budget, and equal results when the first 100 cases run twice |

A failure names the seed and the case. Each fault that is found becomes a small test of its own.

## Alternatives

| Rejected | Reason |
| --- | --- |
| Mount without recovery, or replay into memory | The first returns stale data. In a test no checksum failed. The second is the journal parser that the write work must build anyway. |
| Compute the name hash now | The full definitions that we know of are source code, and the scan needs no hash |
| `ext4-view` 1.0.0, also as a test tool | Axiom needs writes and its own limits, and `e2fsck` checks more than a reader does |
| Load all descriptors at mount | The volume would choose how much memory Axiom uses |
| A core that asks its caller for blocks | Every walk becomes a state machine. The separate parsers keep this possible. |
| Build fixtures in each CI run | Host tests would need Docker, and new packages would change the input |
| `cargo-fuzz` now | It needs a second build and a stored corpus |

## Consequences

- Volumes with pending recovery, errors, or an unclean state need a repair on another system first.
- A lookup takes time in proportion to the directory. In a test, 3,000 names of about 30 bytes took
  47 leaf blocks of 4 KiB. Speed is not measured.
- The volume is busy while a call waits for the disk.
- `mkext4` and `ext4` can share one wrong reading of the format. The check with the real tools is
  there to find it.

## Use of the format documents

The kernel's format book is under GPL-2.0 [A], and the older ext2 document is under the GNU FDL 1.1
or later. Axiom's code is under MPL-2.0, see [ADR 0042](0042-component-licensing.md).

- Take facts such as offsets, values, and formulas. Do not copy sentences, tables, or structure
  definitions. Use Axiom's own names and types.
- Do not read the source of Linux, e2fsprogs, or other GPL implementations. Running the programs and
  looking at their images is fine.
- Name the page and its date in the module that uses it.
- The pages give no rule for the hash of an attribute entry. `mkext4` uses one that was found from the
  hashes that e2fsprogs stores for chosen names and values, and checked with other values.

## Plan

Each step is one review and passes `tools/ci.sh checks`. Each adds its entry to `docs/status.md`.

| Step | Content | Paths besides the two crates |
| ---: | --- | --- |
| 1 | `ext4` with errors, block trait, checksums, superblock, geometry, feature table, `inspect` | `Cargo.toml` (member), `Cargo.lock`, `docs/ARCHITECTURE.md` (`ext4` beside `vfs` and `fat32`), `docs/DESIGN.md` section 10 and `docs/adr/README.md` (links) |
| 2 | `mkext4` with `empty` and its journal, the check script, its CI step | `Cargo.toml` (member), `Cargo.lock`, `tools/check-layout.sh` and `docs/ARCHITECTURE.md` (`tools/mkext4/`), `tools/ext4-images.sh`, `tools/ci.sh`, `.github/workflows/ci.yml`, `docs/DEVELOPMENT.md` |
| 3 | `mount`, descriptors, inodes, extents, cache, `read`. Sets `sparse` and `groups`, the device above 2^32. | None |
| 4 | Directories, `lookup`, positions, index checks, links. Sets `tree` and `names`. | None |
| 5 | Attributes and access list facts, which complete `inode`. Set `attributes`. | None |
| 6 | Fixtures, their lists, `make`, the size test | `tools/ext4-images.sh`, `docs/DEVELOPMENT.md` |
| 7 | Fuzz test, measured case count | `docs/invariants.md` (a section on reading ext4), `docs/DEVELOPMENT.md` |

Until step 5, an inode with attributes reports its access lists as unknown.

## Tests and evidence

| Test | Shows |
| --- | --- |
| Each of the 96 feature bits, set and clear, on a superblock | The result in the tables |
| Two faults at once for each pair of neighboring mount steps | The order of errors |
| One checksum vector from a real image for each row, with both seeds | The inputs |
| Each rule in the tables of checks, broken, with the checksum repaired | The named error, no panic |
| Each limit at its value and one beyond | Exact bounds, such as extent lengths 0, 32,768, and 32,769 |
| A tree that points to itself, a child of the wrong depth, an index in a circle, a directory of unused records | An error or a normal end within the budget |
| A free, hidden, or unused inode, a changed generation, a value of another mount | `NotFound` or `WrongVolume` |
| A device that fails at each read in turn | `Device`, and the same call works after that |
| `mkext4` against the real tools, and the reader against the fixtures | Agreement in both directions |

Evidence from 2026-12-29, on arm64 macOS with Docker. No Axiom code exists yet.

- A trial script written from the documents read images with 1, 2, and 4 KiB blocks, both seeds, and
  both index levels. Every checksum in the table matched, and the scan found every name.
- All fixtures except the dirty one and the single superblocks passed `e2fsck -fn` with status 0.
- `e2fsck` accepts the created profile, an attribute value of 0 bytes, and a descriptor size of
  64 without `64bit`. It reports a regular file of 2 GiB or more without `large_file`.
- The same `mke2fs` command gives other images on arm64 and x86-64, because the sign of the name
  hash differs. So the fixtures use one architecture.

Not verified are volumes that a Linux kernel wrote, real disks, blocks above 2^32, the sets of
`mkext4`, the time of the check and the fuzz test, and the e2fsprogs version on GitHub's runner. The
rules on documents are the project's own caution, not legal advice.

## Sources

All read on 2026-12-29. Pages of *ext4 Data Structures and Algorithms* in the Linux kernel
documentation: A [about](https://docs.kernel.org/filesystems/ext4/about.html), B
[bigalloc](https://docs.kernel.org/filesystems/ext4/bigalloc.html), C
[checksums](https://docs.kernel.org/filesystems/ext4/checksums.html), G [group
descriptors](https://docs.kernel.org/filesystems/ext4/group_descr.html), J
[journal](https://docs.kernel.org/filesystems/ext4/journal.html), S
[superblock](https://docs.kernel.org/filesystems/ext4/super.html). For the sections of the same
name: [inodes](https://docs.kernel.org/filesystems/ext4/inodes.html), [extents and
links](https://docs.kernel.org/filesystems/ext4/ifork.html),
[directories](https://docs.kernel.org/filesystems/ext4/directory.html),
[attributes](https://docs.kernel.org/filesystems/ext4/attributes.html). Also [block
groups](https://docs.kernel.org/filesystems/ext4/blockgroup.html),
[bitmaps](https://docs.kernel.org/filesystems/ext4/bitmaps.html), [special
inodes](https://docs.kernel.org/filesystems/ext4/special_inodes.html), [orphan
file](https://docs.kernel.org/filesystems/ext4/orphan.html), and
[verity](https://docs.kernel.org/filesystems/ext4/verity.html).

- Dave Poirier, [*The Second Extended File System*](https://www.nongnu.org/ext2-doc/ext2.html).
- Ubuntu 24.04 manual pages: [`ext4(5)`](https://manpages.ubuntu.com/manpages/noble/en/man5/ext4.5.html),
  [`e2fsck(8)`](https://manpages.ubuntu.com/manpages/noble/en/man8/e2fsck.8.html),
  [`mke2fs(8)`](https://manpages.ubuntu.com/manpages/noble/en/man8/mke2fs.8.html),
  [`debugfs(8)`](https://manpages.ubuntu.com/manpages/noble/en/man8/debugfs.8.html).
- [e2fsprogs release notes](https://e2fsprogs.sourceforge.net/e2fsprogs-release.html), and
  `/etc/mke2fs.conf` in Ubuntu 26.04 (1.47.2-3ubuntu4) and Debian 13 (1.47.2-3+b12).
- crates.io: [`crc` 3.4.0](https://crates.io/crates/crc/3.4.0) and [`ext4-view`
  1.0.0](https://crates.io/crates/ext4-view/1.0.0), description and license only.
