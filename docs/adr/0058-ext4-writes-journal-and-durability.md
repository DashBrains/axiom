# ADR 0058: ext4 writes, journal, and durability

- Status: accepted
- Date: 2026-12-29

## Decision and scope

The `ext4` library gets a writer. It changes metadata only through the volume's journal, writes file
data in place before the metadata that points to it, and syncs with real device flushes. After a crash,
a replay gives the metadata after some completed operation or step. File data that was overwritten in
place can be newer.

| Part | State |
| --- | --- |
| Journal, recovery of Axiom's own work, crash tests, mode, owner, and times | Decided here and built |
| Freeing blocks and inodes, orphans, shortening in steps, `release` | Decided here and built |
| Allocation, `write`, `set_size`, reading files, `stats` | Decided here and built |
| Directories, names, links, scans, `drop_index` | Decided here and built |
| Recovery of what another system left unfinished, writing attributes and access lists, `fallocate` | Later |

The writer is public in the library. No filesystem service exists yet, so no program can use it.

[ADR 0036](0036-file-authority-and-storage.md) asked for the durability contract. This record builds on
the reader of [ADR 0056](0056-ext4-feature-profile.md). J is the journal page, V the VirtIO
specification. `bs` is the block size. The *header* is the first block of the journal, and the *log* is
the rest. *Home* is the normal place of a block. "Tested" means an observation with the tools or the
kernel named under "Evidence".

## The durability contract

### What the device must do

- A successful flush makes every write that completed before it durable. Later writes can reach the disk
  in any order, or not at all.
- After a power cut each 512-byte sector of such a write holds its old or its new bytes. A larger block
  can be mixed. A sector that no write names does not change.
- After an error and a reset, no old write arrives later.
- A read returns the last completed write, and a later flush keeps the later of two writes.
- The adapter reports when an earlier completed write may be lost, whichever request caused it.

VirtIO does not promise the second item, nor that completed writes survive on a device without a flush.
[V] Mounting for writes on such a device fails with `NoFlush`, unless the adapter knows from another
source that completed writes are durable.

### What each call promises

"Durable" means present after a crash at any later time.

| Call | When it returns | After a crash without a sync |
| --- | --- | --- |
| Plain write | Later reads see the bytes | Below the old size, each sector is old or new, also if the call extends the file. The new size and the bytes from the old size on appear together, or not at all. |
| `fsync`, also of a directory | The file's content and metadata are durable, and every earlier metadata change of the volume | |
| `fdatasync` | As `fsync`, but times can be old | |
| Create, link, remove | The change is visible | Completely or not at all |
| Rename | The change is visible | One of the two states, also for a directory and its `..`. A name that existed durably before is never missing. |
| Truncate | The new size is visible | The old size with the old content, or the new size. Old bytes behind the new size never come back while Axiom grows the file. |

- Metadata changes become durable in the order of the calls.
- After a rename of a new file over an old one without a sync, a crash leaves one of the two complete
  files, unless the new one was overwritten in place.
- After a failed sync the outcome is unknown, and every later sync fails too. The library never reports
  success for data that an earlier flush lost.
- Not promised are atomic writes of several sectors, an order between writes in place, and protection
  from silent damage.

### What a reader can see

Holes, unwritten extents, and the gap between an old end and a later write read as zeros. Bytes of
another or a removed file never appear, also after a crash. Three rules give this:

1. A new block of a file is written whole, with zeros around the caller's bytes, and flushed before the
   commit that points to it.
2. A freed block is not used again until the transaction that freed it is durable.
3. When a file grows, bytes from its old end to the end of that block are written as zeros first. If the
   running transaction made the file shorter and that block stays, the transaction is committed before
   the zeros, or data in their place, go to disk. One mark for the whole transaction is enough. A
   shortening that ends inside a block sets it, for any file, and the commit clears it. While it is set,
   a call commits before it writes anything behind the old end in that block, zeros or data. So a commit
   can come too often, but never too late.

   If the old end lies between two blocks, the file can still have the next one, with old bytes (see
   "Extents"). Then that whole block is written as zeros, or the caller's bytes with zeros around them.
   This needs no commit first. A shortening by Axiom frees such a block, and the file grows only after
   that. So no size that a power cut can bring back shows it.

Emptying a file and rewriting it appear together only if both fit in one transaction and the disk has
other free blocks. Else a crash can leave the file empty or partly written.

### Data mode

File data goes to its home before the commit, which the kernel's guide calls `data=ordered`. Data after
metadata would show old content of other files. Data in the journal is written twice, and the guide
announces its removal. The volume's default mount options are not read.

## Volumes that Axiom writes to

This list is checked before the first write. Anything else is `Unsupported` for writing.

| Feature word | Required | Allowed as well |
| --- | --- | --- |
| Compatible | `0x4` `has_journal` | `0x1`, `0x8` `ext_attr`, `0x10` `resize_inode`, `0x20` `dir_index`, `0x800` `stable_inodes`, `0x1000` `orphan_file` |
| Incompatible | `0x2` `filetype`, `0x40` `extent`, `0x80` `64bit` | `0x4` `needs_recovery`, `0x200` `flex_bg`, `0x2000` `metadata_csum_seed` |
| Read-only compatible | `0x2` `large_file`, `0x8` `huge_file`, `0x40` `extra_isize`, `0x400` `metadata_csum` | `0x1` `sparse_super`, `0x20` `dir_nlink`, `0x10000` `orphan_present` with `orphan_file` |

Other conditions:

- Inodes of 256 bytes or more. `s_min_extra_isize` and `s_want_extra_isize` are at most the inode size
  less 128. A new inode gets the larger of them, and at least 32. This number is a multiple of 4,
  because the reader refuses any other extra size.
- At most 64 groups in a flexible group, and bitmaps and inode tables inside their own, as `mke2fs`
  makes them (tested). No two groups share a bitmap block or a block of their tables. Else
  `Corrupted`, because a change of one group would damage the other.
- The journal is in inode 8, with superblock version 2, block size `bs`, no holes or unwritten blocks,
  at most 64 extents, and at most 60 blocks in their tree.
- `s_first` is 1. `s_maxlen` is at least 1,024 and at most the length of inode 8.
- Journal features: compatible 0, read-only compatible 0, incompatible only `0x1` `REVOKE`, `0x2`
  `64BIT`, `0x10` `CSUM_V3`. With `CSUM_V3`, checksum type 4 and a right checksum. Without it, as in a
  new `mke2fs` journal, the checksum is not checked.
- With `orphan_file`, the rules under "Unlinked and open files".

`large_file` is required because `e2fsck` reports a file of 2 GiB or more without it (tested). The
opposite evidence in ADR 0056 did not reproduce and is corrected with this record.

The defaults of `mke2fs` in Ubuntu 24.04 and 26.04 and in Debian 13 fit this list from 8 MiB on
(tested).

The promises of this record hold for a volume that `e2fsck -fn` accepts. Mounting does not check that
each block has one owner, so on a damaged volume a write to one file can damage another. Backup
superblocks and descriptors are not updated, which `e2fsck` accepts (tested).

### Clean, ours, or neither

A volume is *clean* if the superblock's checksum is right, the recovery flag and `orphan_present` are
clear, `s_last_orphan` is 0, state bit `0x1` is set, `0x2` and `0x4` are clear, and the header's start
and error value are 0. It is *ours* if the mark in the header is right.

- A clean volume is mounted. If it is not ours, it is taken over.
- One that is not clean but ours is recovered if the recovery flag is set or the superblock is torn,
  else `Corrupted`. State bit `0x1` must be set in the superblock as it will be after the replay, else
  `Corrupted`. Axiom never clears it. Without it, the volume could not be opened again after a clean
  unmount.
- One that is neither gives `NeedsRecovery`, and nothing is written.
- Check the superblock's identity, geometry, and writable profile before state bit `0x2`.
  In the journal header, check the magic, block type, and any checksum before its error value.
  State bit `0x2` or a header error gives `HasErrors` before classifying the volume.
  State bit `0x4` gives `NeedsRecovery`, also if the mark is right. Axiom never sets it.

The text of `NeedsRecovery` is: "This ext4 volume has unfinished changes from another system. Mount and
unmount it there, or run e2fsck, and try again." The read-only mount keeps the rules of ADR 0056.

**The mark** lies in the last 8 bytes of the header's padding. [J] Every header write of Axiom sets it.

| Offset | Content, big-endian |
| ---: | --- |
| `0xF4` | `0x4158494F` |
| `0xF8` | CRC32C from all bits set over the header's bytes 0 to `0xF7`, then the superblock's bytes `0x2C` to `0x35` and `0x40` to `0x43` |

The superblock bytes are the mount time, write time, mount count, and time of the last check. Axiom
never changes them. Both parts are needed (tested): a crash of Linux right after a mount shows only in
the superblock, and a recovery by a mount with `ro` only in the header.

**A word in each commit block.** `debugfs` can add a transaction to Axiom's log and be cut before it
changes header or superblock (tested). So Axiom writes `0x4158494F` at offset `0x2C` of its commit
blocks, in the last checksum word. Version 3 uses only the first word, and its checksum covers all. A
complete transaction without the word is `NeedsRecovery`.

Linux and its tools accept both (tested).

**What the mark does not find.** It finds systems and tools that mount, check, or change the volume in
the usual way, but not a journal that was put back over a newer volume, a raw write that is cut before
the superblock changes, or a mix of two copies. Every journaled ext4 volume has this limit. A whole
copy, also of a running volume at one moment, recovers like the original.

**Taking over** means writing one complete header:

- **UUID.** 12 random bytes from the caller, then 4 bytes with 0.
- **Start, sequence.** 0, and the sequence that was there. First block, length, and block size stay.
- **Features, checksum type.** Incompatible `0x12`, the others 0. Type 4.
- **Error value, `s_head`, fast commit blocks.** 0. Linux accepts `s_head` 0 (tested).
- **Mark, checksum.** Over all of this.

A volume of ours whose counter, the last 4 bytes of the UUID, is 2^31 or more also gets new random bytes
when it is opened: in step 1 of a clean mount, or in step 5 of the recovery, when the replayed blocks
are durable. Before that, a new UUID would lose the log.

## The journal

### Format

A descriptor has 16-byte tags, and a UUID field of 16 zero bytes follows the first. An image that starts
with the magic `0xC03B3998` goes to the log with its first 4 bytes as zeros and the escape flag in its
tag. A commit block has the caller's time and Axiom's word. Its checksum type and size fields are 0
(tested). Axiom cannot format a volume yet. A journal gets 1/64 of the volume then, from 1,024 to
32,768 blocks.

The page does not say how checksums start. These rules matched journals of `debugfs`:

| Checksum | Start | Input |
| --- | --- | --- |
| Header | All bits set | Its 1,024 bytes with the field as zero |
| Descriptor, commit | Journal seed | The whole block with the field as zero |
| Tag | Journal seed | `be32(sequence)`, then the block as it lies in the log, after escaping |

The journal seed is the CRC32C, from all bits set, of the UUID **in the header**. That one can differ
from the volume's, and it can change (tested with `e2fsck`, `debugfs`, and Linux).

### Old records in the log

An old commit block with the right number can make an unfinished transaction look committed, and an old
transaction at the start of an emptied log is replayed (tested). So the log is emptied by a change of
its UUID. The last 4 bytes are a little-endian counter, and each header write that empties the log
increments it. UUIDs that differ only in 4 bytes in a row give different seeds, and no record has the
same checksum under two seeds. Under one UUID each log block is written at most once. Only the flag
transaction is overwritten, whose number no later record has.

So no record that Axiom wrote under the same 12 random bytes can pass again. Other old bytes pass with a
chance of 2^-32.

The counter never wraps or carries. Its last value, 2^32 - 1, is kept back for the unmount. A checkpoint
that uses the one before it, after about 2^31 in one mount, leaves no change waiting. From then on every
change, also `release`, gives `RemountNeeded`. Reads, `sync`, and a clean unmount still work, and the
next mount takes new random bytes.

When a header with start 1 goes to disk, block 1 holds no record with its number. After a takeover, the
flag transaction overwrites it first. A cut can leave a first descriptor with the right number and an
old last sector. `e2fsck` then replays nothing and exits with 0. Only if a commit block with that number
lies where the transaction would end, it exits with 1, and Linux does not mount the volume before that.
The files are right both times (all tested). Axiom's numbers only rise, so such a block comes from an
earlier journal.

### The life of the log

S is the sequence in the header, the number of the next transaction. *Flags* are the recovery flag and,
with `orphan_file`, `orphan_present`. They change together. *New* is a UUID with the counter one higher.

| State | Flags at home | Start | Log under the current UUID | After a cut here |
| --- | --- | --- | --- | --- |
| Clean | Clear | 0 | Nothing, or flag transaction S - 1 | Clean |
| Mounting | Clear, torn, or set | 0, new | Flag transaction S - 1, "set" | Torn: superblock from the log. Else as the flags say. |
| Active | Set | 1 | Transactions from block 1, numbers S and up | Replay |
| Checkpoint | Set, or torn | 1 | The same, until the header is written | Replay |
| Emptied | Set | 1, new | Nothing | Nothing to replay |
| Unmounting | Set, torn, or clear | 0, new | Flag transaction S - 1, "clear" | As for mounting. Torn: clear flags from the log, then clean. |
| Replay | Set, or torn | 1 | The transactions that were found | The same replay again |
| Cleanup | Set | 1, new | Nothing, then transactions | Replay, then cleanup goes on |

Metadata at home changes only while a mount would find its new image in the log. With set flags and
start 0 there is nothing to replay, and recovery goes on with step 5.

The flag transaction holds the superblock alone, lies at block 1, and has the number **before** S. So no
other system sees it, and no next writer that starts at S can meet a commit block with its own number.
With number S, `e2fsck` replayed an unfinished transaction of `debugfs` (tested).

| Step | Mount of a clean volume | Unmount |
| --- | --- | --- |
| 1 | Header: new UUID, start 0, sequence S. Flush. | Checkpoint. Its header has start 0. |
| 2 | Log the superblock with the flags set and the right totals. Flush, commit block, flush. | Log the superblock with the flags clear. Flush, commit block, flush. |
| 3 | Superblock to its home. Flush. | Superblock to its home. Flush. |
| 4 | Header: same UUID, start 1, sequence S. Flush. | |

Opening starts with a flush, so that what it reads is durable. Before step 1 it checks all group
descriptors and adds up their free counts. Each count is at most the size of its group, else
`Corrupted`. The sums replace the superblock's totals, because `e2fsck` exits with 0 when only these are
wrong (tested). An unmount clears the flags only if no orphan entry is left on disk, also none of an
unfinished shortening. Else it leaves the state "Emptied".

### Transactions

One transaction runs at a time, with whole images of changed metadata blocks in memory.

| Limit | Value |
| --- | --- |
| Blocks that one operation may change (its credits), and ranges that it may free | 48, 256 |
| Blocks in one transaction | 128 |
| Log blocks of one transaction | 132: 128 images, at most 3 descriptors, 1 commit block |
| Changed blocks in memory, committed or not | 256 |
| Freed ranges that wait | 1,024 |

An operation collects its changes in a set of its own, which joins the transaction if it succeeds and is
dropped if it fails. Before it starts, the library commits if fewer than 48 of the 128 blocks are left,
and also makes a checkpoint if fewer than 48 of the 256 blocks or 256 of the 1,024 ranges are left.

Credits are for the largest tree, with 5 nodes on a path. An insert changes them and adds at most 5.
When a full root moves into a block, that block has free room, so nothing below it splits twice. Each
allocation can need its own bitmap and descriptor.

| Operation | Tree | Directory | Inodes | Bitmaps, descriptors | Superblock, orphan | Sum |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| Write or convert one run | 10 | | 1 | 12 | 1 | 24 |
| Create a file, or a short symbolic link | 10 | 1 | 2 | 14 | 1 | 28 |
| Create a long symbolic link | 10 | 1 | 2 | 16 | 1 | 30 |
| Make a directory | 10 | 2 | 2 | 16 | 1 | 31 |
| Hard link | 10 | 1 | 2 | 12 | 1 | 26 |
| Remove a name | | 1 | 2 | | 2 | 5 |
| Move a directory to a new name elsewhere | 10 | 3 | 3 | 12 | 1 | 29 |
| Rename over an existing name | | 3 | 4 | | 2 | 9 |
| Drop a directory index | | 33 | 1 | | | 34 |
| Start of shortening | | | 1 | | 2 | 3 |
| One step of shortening | 5 | | 1 | 32 | 2 | 40 |
| Free an inode and its attribute block | | | 1 | 4 | 2 | 7 |

"Orphan" is a block of the orphan file, or on the list the inode before the one that leaves. A shared
attribute block costs 1 for its lower count, or 2 for its release. Changes of metadata and growing
change one inode. A step of shortening ends at 48 blocks, 256 ranges, 16 groups, or 16 leaves.

A transaction is committed on a sync, when it is full, when space must be released, at unmount, or when
the caller asks, which the service does at least every 5 seconds while changes wait.

### Commit and checkpoint

A commit writes descriptors and images to the log, flushes, writes the commit block, and flushes. File
data went to its home before that. The first flush is needed. Without the images of a commit block,
`e2fsck` replays a part and exits with 1 (tested).

A commit without changed blocks writes nothing. Axiom's recovery refuses a commit block without images.
Other systems were not tested with one.

A checkpoint commits, writes all changed blocks to their homes, flushes, writes the header with a new
UUID, start 1, and the number after the last transaction, and flushes. A commit that leaves fewer than
132 free log blocks is followed by a checkpoint, except at an unmount, which empties the log anyway.

A replay must not write an old metadata image over a block that now holds file data. The format has
revoke records for this. [J] Axiom writes none. Instead, a freed block that has an image in the log is
not used again until a checkpoint has emptied the log.

### Recovery

Only what leads to the log is trusted at home: the superblock's geometry, the descriptor of the group
with inode 8, inode 8, and its extent blocks. Axiom never changes inode 8, these extent blocks, or the
place of the inode table. So a torn write cannot hide the log.

| Step | Rule |
| --- | --- |
| 1. Check the journal | The conditions above, and the mark. Inode 8 has a right checksum. Its extents lie inside the volume, outside fixed metadata, and do not overlap. The first 15 words of `s_jnl_blocks` equal its extent root. |
| 2. Scan | From block 1 with number S, never round the end, up to the first block without the magic, the number, or a right descriptor or commit checksum. Only transactions with a commit block count. One without Axiom's word is `NeedsRecovery`. A descriptor that runs past the log or has malformed tags without a verified Axiom commit also gives `NeedsRecovery`. A revoke record with a right checksum is `Corrupted`. |
| 3. Check the content | Every tag checksum matches. Every target is inside the volume and outside the journal. No image changes inode 8, its extent blocks, the table address in its group's descriptor, or the superblock's geometry, UUID, or journal fields. Descriptors, the superblock, the blocks of the orphan file, and the root directory are checked **as they will be after the replay**. Clear flags with an entry in the orphan file are `Corrupted`, and so are a clear state bit `0x1` and two groups that share a block of metadata. The memory for the mount is allocated. The group descriptor must still show inode 8 in its initialized, used part. Else `Corrupted`, or `HasErrors` for state bit `0x2`. Nothing has been written yet. |
| 4. Write | The last image of each block, with the magic put back where it was escaped. Flush. |
| 5. Empty the log | Header with a new UUID, start 1, and a number two above the last transaction, or one above S if there was none. Flush. |
| 6. Totals | Blocks read before step 4 came from the images, so the cache stays valid. The free counts are added up as in a clean mount. If the superblock differs, a transaction corrects it and is committed. |
| 7. Cleanup | Ordinary transactions finish the orphans. Then it is `Ready`. |

All orphan entries and their inodes are checked before step 4, with all that the record of an inode
shows. A file or directory must use extents, also without a block. The root of the tree must have a
valid header and entries in order, inside the volume, and without a block twice. `i_blocks` must count
at least the blocks that the root and the attributes need. An operation makes the same checks before it
adds an entry. Step 7 reads the nodes, bitmaps, and attribute blocks of the orphans, and compares each
block with the fixed metadata. If one is damaged or lies there, the step changes nothing, the log gets
state bit `0x2`, and the mount fails with `Refused`. Earlier steps stay, and the next mount for writing
refuses the volume. An orphan without a name can be any kind of inode, one with a name only a regular
file.

Step 3 looks through the images, because a cut during a checkpoint can tear an orphan block at home
while its right image is in the log. Until step 5 is durable, a replay can be repeated.

If step 4 repaired a torn superblock from an unmount's flag transaction, start is 0 and the flags are
clear. So the volume is clean, and a clean mount follows instead of steps 5 to 7. Start 1 with clear
flags would be `Corrupted`.

### A torn superblock

The superblock has its checksum in its second sector and its changing fields in its first. So it goes
home only while a committed copy is in the log. If the checksum at home is wrong, the library scans from
block 1 with number S, or with S - 1 if the start is 0. It continues only if

- the magic, revision, creator, features, and geometry pass their checks, and the mark is right;
- the last committed image has a right checksum and the same UUID, geometry, and features, where the
  recovery flag and `orphan_present` may differ from home. In the image, both are set or both are clear
  if the volume has `orphan_file`.

Otherwise the result is `Corrupted`, or `NeedsRecovery` if the mark is wrong, and nothing is written.
After an image from an unmount, with clear flags, a clean mount follows.

Linux refuses such a volume. `e2fsck` needs a backup superblock, which a single-group volume lacks. A
Linux mount with `sb=` loses synced changes (all tested). The header needs no copy. All that changes in
it, with its checksum at `0xFC`, is in its first sector.

### Rejected

- Recovery of another system's log is possible, see "Evidence", but needs revokes, wrapping, and orphans
  that Axiom may not be able to change.
- Fast commit is a second log format and saves no flush.
- Clearing old records costs writes and a flush per checkpoint.

## Allocation

Memory keeps two numbers for each group, from the descriptors that every mount reads: free inodes, and
*usable* blocks, which are its free blocks less those that wait. They change when a set joins the
transaction. So choosing a group reads no block.

- **Blocks of a file.** Directly after the file's previous extent, even if fewer blocks than wanted are
  free there. Else in the inode's group, or the next one, going round, with as many usable blocks as
  wanted. Else in the one with the most. There the first free run of the wanted length is taken, else
  the longest.
- **Tree and directory blocks.** In the inode's group, else in the next with a usable block.
- **Inodes.** A file in its directory's group. A directory in the one with the most free inodes of the
  next 16. Then the following groups.

A tree has at most depth 5, and an extent at most 32,768 blocks. A file that would need more is
`NoSpace`. If all nodes on the way to a block are full at depth 5, a write into a hole or an unwritten
extent there is `NoSpace` too, also if it needs no new entry. The check assumes the most entries that
such a write can add.

**Bitmaps and counters.** One transaction changes the bitmap, its checksum in the descriptor, the
group's free counts, for a directory its `bg_used_dirs_count`, the descriptor's checksum, and the
totals.

**Uninitialized groups.** The bitmap on disk is not valid while its flag is set. The library computes
it, and the descriptor's free count must agree, else `Corrupted`. The first allocation writes the bitmap
and clears the flag.

- **`BLOCK_UNINIT`.** By physical place: the group's own superblock backup with descriptors and reserved
  descriptor blocks, every bitmap and table block of any group of the flexible group that lies inside
  it, and all bits behind its last block.
- **`INODE_UNINIT`.** Reserved inode numbers, which small groups can be full of, and all bits behind the
  last inode.

`mke2fs` never leaves the last group without a bitmap, nor a group that holds tables of another one.
`e2fsck` complains about both (tested). The library computes such a bitmap too.

`e2fsck` rejects clear bits behind the end, and a used inode in the unused part of the table (tested).
So inodes are taken from that part in rising order, and `bg_itable_unused` follows. Unused records can
hold old bytes, so none is read, and a new inode is written over its full size.

**Damage must not spread.** A block that is written or freed must be inside the volume, and outside
fixed metadata, the reserved blocks of `resize_inode`, the journal, the orphan file, and the bitmaps and
tables of its flexible group. A block to free must be marked as used, and one to allocate as free. The
group of a block that a file already has must have a valid bitmap. No operation writes a block that it
also frees, or one that waits. Else `Corrupted`.

A damaged bitmap can also call a block free that is in use. So each operation keeps a list of the blocks
that it has read as metadata. All its reads but that of the superblock, whose place is fixed, go through
one function, which adds them. All new blocks come from one other function. That one refuses a block that
is on the list, one with an image in memory, and the last block of the old end, whose bytes the operation
still needs. The error names the bitmap. A block can also be read after it was handed out or freed. So
the list is searched again before a block gets its first bytes, for blocks that an operation writes in
place, and for blocks of data that it frees. The last of these checks comes after
all allocations and before the first write of the operation. When bytes of a file go to a block, the
cache forgets what it had from there.

An operation reads only what it needs. It does not find that a bitmap calls a block free that belongs to
something else: another file, a node of its own file away from the place that it changes, or a block of
names of the directory. A damaged descriptor can also say that a bitmap lies on such a block.

**No space.** Without a usable block, waiting blocks are released by a commit, or by a checkpoint, and
the choice is made once more. `NoSpace` changes nothing. `write` returns the count that it finished
before. Removing, shortening, and releasing need no block. An ordinary call gets `NoSpace` when the free
count would fall below `s_r_blocks_count`, unless the service allows it. Tree blocks for an existing
unwritten extent may always use this reserve. On a full disk, a write into such an extent can still
fail.

### Extents

- **Add.** Merged with a neighbor in the same leaf if ranges and state fit. Leaves are never merged,
  which `e2fsck` accepts (tested).
- **Full node.** Split in half. A full root moves into a new block, and the depth grows by 1.
- **Write into an unwritten extent.** The data is written first. Then the extent becomes up to three.
  Parts of a written block that the caller did not name are zeros.
- **Remove.** From the end of the file, in steps that can cut an extent. A node without entries is freed
  with its entry in the parent. An empty root has depth 0.
- **Keys.** The key in a parent equals the first logical block of its child. `e2fsck` rejects a lower
  key and an empty leaf (tested).

`e2fsck` rejects written blocks beyond the end of the file, with one exception. It accepts one block
that starts exactly at the end while the inode has all extents. It rejects two such blocks, one in a
tree with nodes, and one behind an end inside a block (tested). So size and new extent change in one
operation, and a shorter size without freed blocks needs an orphan entry.

A file can come with that one block. Rule 3 under "What a reader can see" keeps its old bytes hidden
when the file grows. A new extent in front of the end can move the extents to a node, and `e2fsck` would
then reject the file. So before such a write, the call frees everything behind the end, writes nothing,
and the caller repeats it. The tree is valid after each such call, so this needs no orphan entry.

`i_blocks` counts data, tree, and attribute blocks in units of 512 bytes. If the inode uses block units,
they stay.

## Directories and inodes

### Directories

A change needs a complete scan first, which can take several calls. A scan takes one of 64 places, which
keeps the handle of the directory, the name, and for ancestry both directories. The caller gets only a
`ScanId`, with the mount and a number that is never used twice in it. The change takes name and
directory from the place, so they cannot differ.

- **`Find` a name.** The entry, or room for the name, or that the index must be dropped first.
- **`Empty`.** Whether only `.` and `..` exist.
- **`Ancestry`.** Whether the target lies below the directory that moves.

A scan ends when

- a change used it and succeeded, or the caller calls `end_scan`, which it must do for every other scan;
- a 65th scan starts and takes the place that was idle longest;
- its directory changed, was removed, or lost blocks in `release`, or for ancestry any directory got
  another parent.

An ended number gives `Stale`. A change without a scan that it needs, or with one that is not complete or
had another question, gives `WrongScan`. It ends no scan if it fails. A scan that finds damage gives
`Corrupted` and freezes nothing, because it changes nothing.

Writes to files and changes of other directories end no scan. `.` and `..` are refused in every change
with `InvalidName`.

- **Insert.** Uses an unused record or the slack of a live one. Else a new block is added at the end.
- **Remove.** The record before takes over its length. The first record of a block gets inode 0.
- **Live records.** Never move. A position from `read_dir` inside a merged record continues at the next
  one, and each entry that stays is returned once.
- **Size.** A directory does not get shorter. A block that another system left behind its end is written
  whole when the directory grows into it.
- **Type in the entry.** Always from the inode. `e2fsck` rejects a wrong one (tested).

**Index.** Removing an entry and changing `..` keep a hash index valid. Inserting needs the hash of the
name, which the format pages do not define. So `drop_index` removes the index before the first insert.
It is a call and an operation of its own, and makes every scan of the directory `Stale`.

The inode loses its flag `INDEX`. In the root, the record of `..` ends 12 bytes earlier, and in each
interior block the unused record does. A checksum tail follows in both. Entries stay. `e2fsck` accepts
the result, `-D` builds an index again, and Linux works in such a directory (tested). `e2fsck -fy` also
rebuilds each directory of 3 blocks or more without an index, apart from `lost+found`. The directory is
shorter then or has an index (tested with 1.47.0). More than 32 interior blocks, about 60 MiB of directory
at 4 KiB, are `Unsupported` for inserts.

A `Find` scan of an indexed directory that finds nothing gives `MissingInIndex` and not `Missing`. A
change that uses it gives `Indexed`.

### Names and links

- **Create.** Inode, first block if needed, entry, and counters in one operation.
- **Hard link.** Not for a directory or a file without a name, and at most 65,000 links.
- **Directory links.** 2 plus the subdirectories. Above 65,000, 1 with `dir_nlink`, else `TooManyLinks`.
  A value of 1 stays. A higher count of another system goes down as usual, and one below 2 without
  `dir_nlink` is `Corrupted`.
- **Remove a directory.** Needs an `Empty` scan. The parent loses a link. If `..` does not name the parent,
  or the link count is neither 2 nor 1, the directory is `Corrupted`.
- **Rename.** One operation. It replaces an entry by changing its inode number and type in place. Two
  names of one inode change nothing. A directory replaces only an empty directory, and a file only a
  file.
- **Links after the rename of a directory.** Same parent: unchanged, or one less if it replaced a
  directory. Two parents: the old one has one less, and the new one has one more, or the same if it
  replaced a directory. A replaced directory has 0 and becomes an orphan.
- **Rename of a directory to another parent.** Needs an `Ancestry` scan. `..` changes with it.
- **Symbolic link.** Up to 59 bytes in the inode. Longer ones, below `bs`, in one block with zeros
  behind them, written before the commit. The reader accepts exactly `bs` bytes, but `e2fsck` calls it
  damage, and Linux does not create it (tested).

### Inodes

- **Generation.** One more than in the old record, and never 0. 1 if the record is in the unused part of
  the table.
- **Freed inode.** All zeros except generation, extra size, and checksum. `e2fsck` accepts it (tested).
- **Times.** The caller gives the time. Outside -2^31 to 2^34 - 2^31 - 1 seconds it is `InvalidTime`.
  Change and modification times follow the operation. The library never changes the access time by
  itself.
- **Owner, mode.** Set by the service, which also clears setuid bits.
- **Attribute block.** Freeing an inode lowers its reference count, or frees the block at 1.
- **Access lists.** Kept. Changing the mode of an inode with one, and creating in a directory with a
  default list, gives `AccessList`. A link and a rename into such a directory work, because a default list
  is only for new files.
- **Flags `IMMUTABLE`, `APPEND`.** Every change gives `Protected`. A new file gets no flags from its
  directory.
- **An extra size below 24, flag `JOURNAL_DATA`, block-mapped content, or content that the reader
  refuses.** No change of content and no removal of the last link: `Unsupported`. With the small extra
  size, no change at all.

A size can grow without blocks. A file has at most 2^32 - 1 blocks, because `e2fsck` refuses the size of
one with 2^32 (tested). A larger one is `FileTooLarge`.

### Unlinked and open files

When a link count falls to 0, `remove` or `rename` adds an orphan entry in the same operation and
returns the handle. The file stays readable and writable. The service calls `release` when the last user
is gone. `release` accepts only an orphan without a name. It frees the blocks in steps, from the end,
and then the inode. Shortening a file sets the new size and the entry in one operation, then frees in
steps. The entry goes in the operation that frees the last block behind the end. A file without a name
loses its entry and its inode in one operation of its own, after the last block.

An inode has at most one entry on disk. Memory keeps two facts: the shortening is not finished, and no
name is left. The entry goes when neither holds.

A larger size, or a write that ends behind the current size, first finishes the shortening, one step for
each call, which returns `More`. After a crash, mounting shortens an orphan with links to its size and
removes one without links. `e2fsck` and Linux do the same (tested).

| | List, without `orphan_file` | Orphan file |
| --- | --- | --- |
| Entry | `s_last_orphan` names the first inode. The deletion time field of each names the next, or 0. New ones go to the front. | Inode number in a free place of a block |
| Checksum | That of the superblock and inodes | Inode seed of the orphan file, `le64(physical block)`, then the block up to its last 8 bytes. Not on the page, but it matched three real blocks. |

A volume uses one form, and an entry in the other is `Corrupted`. Only Axiom's own orphans are read. So
a list longer than 4,096, or an entry for a free or hidden inode, is `Corrupted` too.

**The orphan file is reserved.** `s_orphan_file_inum` is at least `s_first_ino`, at most the inode
count, and not a quota file. The reader already hides it, so no call reaches it. It is a regular file
with a right checksum and 1 to 512 blocks, no holes or unwritten ones. Each has the magic `0x0B10CA04`
and a right checksum. The blocks count as fixed metadata. Axiom never changes the inode.

**Places.** Memory holds up to 4,096 orphans in list order, so removing one needs no walk. An orphan
file with fewer places lowers this capacity C. The service says for each name that `remove` or `rename`
takes away whether the file is in use.

| Entry | Allowed if |
| --- | --- |
| File in use that loses its last name, also through `rename`, and also if `set_size` already gave it an entry | Fewer than C - 16 such files exist. A new entry also needs the next row. |
| Shortening of a file with a name | Both kinds together stay at C - 1 or below |
| File that nobody uses | Any place is free |

Else the call is `TooManyOrphans` and changes nothing. So one place belongs to reclaiming alone.

## Errors

- A failed read gives `Device` and changes nothing, if no earlier write is in doubt.
- Bad metadata before a change gives `Corrupted`. What was valid is committed with state bit `0x2`, and
  the volume is frozen.
- All other failures give `Device` and freeze the volume: a write of file data, the log, a commit block,
  a flush, a checkpoint, and any request after which the adapter reports that writes may be lost.
- After a failed write, its range has old, new, or mixed bytes, and new blocks were not added. After a
  failed commit, the outcome is unknown until the next mount. After a failed checkpoint, the changes are
  durable in the log.
- A failed recovery can be repeated.
- `RemountNeeded`, when the log's counter is used up, comes before a change starts and freezes nothing.

*Frozen* means that every later change and every sync gives `ReadOnly` with the first cause, until the
volume is mounted again. Reads go on and show unsaved changes from memory. If earlier writes may be
lost, reads of file data give `Device`, because old bytes could pass as new ones. The service must
report the state. No write or flush is repeated.

The driver resets the device after most failures, and then no unflushed write is certain. So a failed
write of file data freezes the volume too. An I/O failure sets no error bit, since a replay repairs it.

## The interface

The writer is part of the package `ext4`, without unsafe code. Names can change.

```rust
pub trait BlockWrite: BlockRead {
    /// One or more whole filesystem blocks in a row, at most 32 KiB.
    fn write(&mut self, offset: u64, data: &[u8]) -> Result<(), DeviceError>;
    fn flush(&mut self) -> Result<(), DeviceError>;
    /// True from the moment that an earlier completed write may be lost.
    fn writes_lost(&self) -> bool;
    fn persistence(&self) -> Persistence; // Flush, WriteThrough, Unknown, or ReadOnly
}

pub struct Handle { /* mount, inode number, generation. Private and Copy. */ }
pub struct ScanId { /* mount, number. Private and Copy. */ }

impl<D: BlockWrite> Opening<D> {
    pub fn new(device: D, now: Timestamp, random: [u8; 12]) -> Result<Self, OpenError>;
    pub fn step(self) -> Result<OpenStep<D>, OpenError>; // More(Self) or Ready(WritableVolume)
}

impl<D: BlockWrite> WritableVolume<D> {
    // `lookup`, `read`, `read_dir`, `read_link`, and `attribute`, as in the reader, with a `Handle`.
    pub fn root(&self) -> Handle;
    pub fn handle(&mut self, number: InodeNumber) -> Result<Handle, WriteError>; // of an entry
    pub fn inode(&mut self, file: Handle) -> Result<Inode, WriteError>;
    pub fn stats(&self) -> VolumeStats;
    pub fn scan(&mut self, question: Question<'_>) -> Result<ScanId, WriteError>;
    pub fn continue_scan(&mut self, scan: ScanId) -> Result<Answer, WriteError>; // or More
    pub fn end_scan(&mut self, scan: ScanId) -> Result<(), WriteError>;
    pub fn drop_index(&mut self, directory: Handle, now: Timestamp) -> Result<(), WriteError>;
    pub fn create(&mut self, new: Create<'_>) -> Result<Handle, WriteError>;
    pub fn link(&mut self, link: Link) -> Result<(), WriteError>;
    pub fn remove(&mut self, entry: Remove) -> Result<Option<Handle>, WriteError>;
    pub fn rename(&mut self, change: Rename) -> Result<Option<Handle>, WriteError>;
    pub fn write(&mut self, at: WriteAt<'_>) -> Result<WriteStep, WriteError>;
    pub fn set_size(&mut self, change: SetSize) -> Result<Progress, WriteError>;
    pub fn set_metadata(&mut self, change: SetMetadata) -> Result<Inode, WriteError>;
    pub fn release(&mut self, file: Handle, now: Timestamp) -> Result<Progress, WriteError>;
    pub fn sync(&mut self, scope: SyncScope, now: Timestamp) -> Result<(), WriteError>;
    pub fn waiting(&self) -> Waiting; // changes, orphans, frozen or not
    pub fn unmount(self, now: Timestamp) -> Result<Unmounted<D>, UnmountError<D>>;
}
```

- **`Handle`.** One of another mount gives `WrongVolume`. Every call reads the inode record again
  through the cache. A free inode or another generation gives `Stale`. An inode without links is
  accepted only while it is an orphan of this mount. A handle can meet another file only after 2^32 uses
  of its inode in one mount.
- **`fdatasync`.** Commits, unless the running transaction holds nothing but changed times. A filled
  hole or a converted extent is more than that. Else it only flushes.
- **`sync` with nothing to commit.** Flushes once if any data was written since the last flush.
- **`ScanId`.** One of another mount gives `WrongVolume`, also in the change that uses it.
- **`unmount`.** `Clean`, or `OrphansLeft` with the number of all entries, unfinished shortenings
  included. The next mount for writing finishes them. Both, and an error, return the device.

The reader changes in four places. Its read-only mount behaves as before.

- Its functions also run on `Overlay`, which returns a changed block from memory, or an image during
  step 3 of a recovery. A cache slot is dropped when its block changes.
- Decoding an inode can accept 0 links, if the caller asks for it.
- A directory position inside a record continues at the next one. The read-only mount still gives
  `InvalidPosition`.
- The checks of an inode's mount number move behind the `Handle` check.

### Memory and work

Memory is allocated once, at the mount, and no later call allocates. A volume of 16 MiB takes 1,398 KiB
with blocks of 4 KiB, and 477 KiB with blocks of 1 KiB (measured). With 4 KiB, the images of 256 changed
blocks and 48 for the running operation are 1,216 KiB of that, the reader has 68 KiB, and ranges,
orphans, and scans have less than 96 KiB. The list of the blocks that an operation has read has 512
places, 4 KiB, which is more than all visits of one operation. A few single blocks and small tables have
the rest. The numbers per group take 8 bytes each, 64 KiB for 1 TiB. A recovery also holds the images of
the log, at most 1 MiB, until they are at home. The tables for checksums are 16 KiB of constant data.

| Work in one call | Limit |
| --- | --- |
| Metadata visits | 192. An allocation needs at most 15: 5 for the group of the wanted block, if that block is taken, and 10 for the group it chooses. The 10 are two for the descriptor, and two rounds over the 4 descriptor blocks of its flexible group, if it computes the bitmap. With bitmaps on the disk it needs 10 in all. 335 for dropping an index: 10 for the root and for each of 32 blocks below it, and 5 for the inode. Scans keep the reader's 64. |
| File data in `write` | One run of at most 64 blocks |
| A commit, and a checkpoint, that the call needs | 132 block writes and 2 flushes, and 257 with 2 more |
| `Opening::step` | 64 blocks of the log, of the orphan file, of its extent tree, or of descriptors, or one step of an orphan |

The dearest write of the tests changes 21 blocks and makes 76 visits. It adds a node on each level of the
deepest tree that can still grow, and takes blocks from six groups. The dearest change of a name does the
same to the tree of a directory: a new directory changes 26 blocks and makes 88 visits, and a rename
changes 26 and makes 95. Dropping the largest index changes 34 blocks and makes 334 visits.

Ordinary calls cost much less. This is what they need on volumes with the default groups of `mke2fs`, in
a small directory. Changed blocks and visits are those of the dearest call in the row. A pair is for
blocks of 1 KiB and of 4 KiB. A test compares these numbers with the library.

| Calls | Changed blocks | Visits | Reads | Writes | KiB written | Flushes |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| Mount | | | 10, 9 | 6 | 6, 24 | 6 |
| Create a file | 5 | 10 | 4 | 0 | 0 | 0 |
| `fsync` after it | | | 0 | 7 | 7, 28 | 2 |
| Write 1 MiB to it | 4 | 9 | 2 | 32 | 1,024 | 0 |
| `fsync` after it | | | 0 | 6 | 6, 24 | 2 |
| Write 1 MiB over it | 1 | 5 | 0 | 32 | 1,024 | 0 |
| `fdatasync` after it | | | 0 | 0 | 0 | 1 |
| Rename it | 2 | 12 | 0 | 0 | 0 | 0 |
| `fsync` after it | | | 0 | 4 | 4, 16 | 2 |
| Rename a file over it | 4 | 17 | 0 | 0 | 0 | 0 |
| `fsync` after it | | | 0 | 8 | 8, 32 | 2 |
| Remove a file | 4 | 11 | 0 | 0 | 0 | 0 |
| `fsync` after it | | | 0 | 7 | 7, 28 | 2 |
| `fsync` without a change | | | 0 | 0 | 0 | 0 |
| Create 64 files | 7, 6 | 14, 11 | 16, 4 | 0 | 0 | 0 |
| `fsync` after them | | | 0 | 25, 11 | 25, 44 | 2 |
| Checkpoint | | | 0 | 24, 11 | 24, 44 | 2 |
| Unmount | | | 1 | 5 | 5, 20 | 4 |
| Unmount with a change | | | 1 | 19 | 19, 76 | 7 |

- A name changes only in memory. Its scan and its change need no write, and few reads once the directory
  was used. The cost comes with the sync.
- A sync writes each changed block once, with a commit block and one to three descriptors, and flushes
  twice. So one `fsync` for many changes is much cheaper than one for each. A checkpoint writes the
  blocks once more.
- A `write` takes 64 blocks at most, so 1 MiB needs 16 calls with blocks of 1 KiB and 4 with 4 KiB. The
  device gets it in 32 requests of 32 KiB. New bytes over old ones need no commit, and one flush makes
  them durable.
- The time of a call depends on the device and its flushes. Nothing here was measured on a real disk.

### Blocking, and what the service must do

The trait blocks, so a slow flush delays every client. Encoders and rules stay separate from the device
calls, so a later version can hand out batches of writes, which mapped files need.

The service must

- order the changes of one directory from the scan to the change, and take two directories by inode
  number;
- rename one directory to another parent at a time, keep at most 64 scans, and end each one, also after
  a cancelled request;
- count a user in the same step as the lookup, and call `release` once, after the last user;
- release an unused file that was removed before it removes the next one;
- write its own changed pages before `sync`, ask for commits, and supply times and random bytes.

## Crash tests

The device in memory keeps a durable image and the writes since the last flush. A cut can come after
every write and every flush. Unused blocks and inode records start with bytes that are not zero. Each
cut gives several images:

- **Required.** None and all of the waiting writes, all but the last, only the last, both halves of each
  superblock and orphan block. A superblock torn in step 3 of an unmount, then a cut after each write of
  the next mount.
- **Directed.** An old record at the next log place with the same number, as a transaction and as a lone
  commit block. A first descriptor with an old last sector, alone and with an old commit block of its
  number at the end of its transaction. One torn block with another that is missing. Two writes to one
  sector. A cut of the recovery, and of the first commit after it.
- **Another system.** Flags set with an unchanged header. An unfinished transaction. A finished one with
  an equal start and sequence, with and without a changed superblock. Axiom must refuse and write
  nothing.
- **Random.** Subsets of the waiting writes with torn blocks, spread evenly over the gaps between
  flushes. Only this class has a budget.

Random numbers start from the seed `0x4158494F4D435253`, and a failure names all that repeats it. The
*fixed mix* is 200 calls that change metadata, sync, and mount, on four volumes, and a script for each
kind of change of files and names, on one or two volumes. The scripts include

- a write across the old end, holes, unwritten extents, three tree depths, a full disk, and emptying and
  rewriting a file;
- shortening into written and unwritten extents of several blocks, also over the border of two groups,
  and with the limit of 16 groups in the middle of an extent;
- growing during a shortening, shortening an open file without a name, a full orphan table reached in
  each way, and a shared attribute block;
- a rename of each kind, long links, a dropped index, a takeover with wrong totals, a full log, a
  transaction with 128 blocks, a second life after a crash, and another writer after a clean unmount;
- an unmount during a shortening, a crash with the counter at 2^31, and its end with a small limit.

A random test plants files with extents of 1 to 70 blocks and trees up to depth 5. Every other extent
of several blocks lies over the border of two groups if there is a free one. It shortens each file up to
four times to any byte, with syncs, checkpoints, mounts, removals, and new bytes in usable blocks
between the steps.

Another random test writes, grows, and shortens files at random places, and cuts the power at every
write. A third one does this without cuts at the end of a file with full tree nodes, and compares every
byte there after each call.

40 random sequences of 60 calls use all operations together, with few names and sizes, so that they
collide: names, writes, growing, shortening, open files without a name, metadata, both kinds of sync,
checkpoints, mounts, and the reserve. Every fifth one starts on an almost full disk. The model says for
each call what it must give. Volumes have 1 and 4 KiB blocks, both orphan forms, both checksum seeds, at
most 8 MiB, and groups of 256 to 1,024 blocks in flexible groups of 4. A few have up to 64 groups. Other
tests cover the high bits of block numbers, 64 live scans with a forgotten one, handles and scans of
another mount, state bit `0x4`, and both computed bitmaps.

**What is legal.** A model that shares no code with the writer holds tree, content, and metadata after
each call and each step. After recovery the volume must equal one of these states, from the last one in
a durable commit block, also without a sync, to the last that started. A sector that was overwritten in
place since its last sync can hold any version since then. Every block carries the file, the offset, and
the version.

- Recovery, model, and a walk by a separate parser that counts every block, link, and free bit run in
  `cargo test`, with a target of 60 seconds in a debug build on the CI runner. A tenth of the recoveries
  of the mix is itself cut at every write and run again. For the scripts and the random sequences it is
  one in 80.
- `e2fsck -fy` on the raw image and then `-fn` give status 0, no "wrong" or "Fix", and legal names and
  content. This runs in `tools/ci.sh ext4`, with a target of 2 minutes. It gets all disks of the mix of
  metadata and of two takeovers, every second one of the scripts for orphans and of four random
  sequences, and every eighth one of the other scripts. These are 16,268 disks, with required, directed, and random cuts.
  The number for each script and the total are fixed, so a run with fewer disks fails.
- Every read, write, and flush of the fixed mix fails once, with and without lost writes.

A raw image with a torn superblock goes to `e2fsck` after Axiom's recovery. `e2fsck -fy` may exit with 1
only with text from a short list of exact lines: for volumes with `orphan_file`, and for the directed
first descriptor with an old commit block. Its line is `Journal checksum error found in <device>`. A raw
image with orphans gives a line for each inode that `e2fsck` removes, and status 1 with `orphan_file`.
If a file with a name waits to be shortened, or if a commit block is torn while an orphan waits,
`debugfs` replays the journal instead, and the bytes must equal those of Axiom's replay. A copy gets the
old sizes back, and `e2fsck -fn` must then complain about exactly what waits: each file without a name,
an orphan file with entries, and each inode of a list that names a next one. Other files with a name
give no line, so the tests look for their entries on the disk themselves. The lines are compared with
the numbers of their inodes, blocks, and groups.

For a commit block torn across sectors, `e2fsck` prints `Journal transaction <number> was corrupt, replay
was aborted.` and exits with 0. The files are right, because `sync` had not returned.

**Mistakes that must fail**, each a switch in the test build:

- A missing flush before or after the commit block, after the home blocks, or after the header.
- The log emptied before the home blocks are written, or without a new UUID. New random bytes before the
  replay, or a counter that wraps.
- Flags cleared at an unmount during a shortening, or start 1 after a repair from an unmount. State bit
  `0x4` taken for clean.
- A mark over UUID, start, and sequence alone, a mark that is not refreshed, or no word in commit
  blocks.
- A flag transaction with number S. A torn superblock whose `orphan_present` counts as a difference.
- A home superblock without a copy in the log, or cleanup while the start is 0.
- An orphan block that is checked at home, or a log that moves its own journal.
- File data written after the commit. A freed data block used before the commit, or a freed metadata
  block before the checkpoint.
- A tail changed in place after an uncommitted truncate, or not cleared in a new block.
- A block at the end that keeps its old bytes when the file grows, or that stays when a write in front of
  it adds an extent.
- A shortening that frees blocks the file keeps, leaves the old length in the last extent, makes an
  unwritten extent written, or rounds the size down to whole blocks.
- Growing before a shortening is finished. A second orphan entry, or one removed too early.
- `fdatasync` without a commit after a file grew, a hole was filled, or an extent was converted.
- A recovery that ignores order, escapes, or the last commit's checksum. Wrong totals that stay.
- A forgotten checksum, group counter, or `i_blocks`. A failed flush that is tried again with success,
  and a reset in a read that nobody notices.
- A wrong type in an entry, a wrong link count of a file or a parent, `..` that stays after a move, an old
  name that stays after a rename, or a replaced file without an orphan entry.
- An index whose flag stays, or whose root has an old checksum.
- A long link that is committed before its target is written, or with old bytes behind it.
- A scan that lives after a change of its directory or of the way to the root, or a move below itself.

The first target of 30 seconds for the library's tests did not hold. With all operations they took 49
seconds on the CI runner, spread evenly over the scripts. Each of them guards a rule, so none was
dropped.

**Damaged volumes.** A fuzz test damages 5,000 volumes and makes 32 changes on each, as a service would,
with scans, open files, syncs, and mounts. The bases are generated volumes, volumes of `mke2fs`, and both
kinds after use by the writer, cut off or unmounted. Nothing may panic or write outside
the volume. No call may exceed its limit of requests, and none has a limit of time, because that would
depend on the host. No write may reach the superblock, a descriptor, or a table without a copy in the
log. The header of the journal is written in place, and only when everything before it is durable. A log
block is written only as the next one of a transaction. The library counts its credits and visits
itself, and a call that exceeds them fails the test.

A change that succeeds on such a volume may change the inodes, directories, and trees that it names, with
their bitmaps, counts, and orphan entries. It may write to a block that a damaged tree or bitmap gives to
its file, also if another file has it too, and take an inode or a block that a damaged bitmap calls free.
It may not change any other block or inode. A change that fails leaves nothing behind, and one that finds
damage freezes the volume.

After a change that succeeds, the caller finds the new size, the new bytes, and the new name. A question
about them that fails also fails the test. There is one exception. If a damaged bitmap calls a block of
names of the directory free, or a damaged descriptor puts a bitmap there, the change can write over that
block. The new name is then behind damage, as the names of that block are.

Another mount finds the same metadata, names, targets of links, and first and last 32 KiB of each file
that was changed or lies near the damage. This does not hold for a file that waits for the mount to
shorten or remove it, nor for the content of one whose blocks the mount writes, because a damaged tree
names fixed metadata or a node of a file that waits.

The test demands a least number of successes for each operation, and of refusals for each that can meet
damage. `set_metadata` and `sync` cannot. The first reads what the search for the handle has just read,
and the second writes what is in memory. There are such numbers for each place of damage that a mount
finds as well. So the test cannot pass while the damage no longer reaches the writer.

A second run makes changes on whole volumes. There no call may find damage, and 40 KiB on each
side of a write or a new end must stay as they were. At the end a count of all files must give the bitmaps,
the free counts of each group and of the volume, the directories, the links, the blocks of each inode,
and the users of each attribute block. That a shared attribute block goes only with its last user is
checked by the tests of the library, because this run removes no such file.

## Consequences

- A volume that crashed under Linux must first be recovered there or by `e2fsck`. So must one that
  crashed under Axiom and was then changed by `tune2fs`, which replays the log but leaves the orphans
  (tested).
- On a volume that needs recovery, a partial restore, a raw edit, or a mix of two copies can damage
  files, as on every journaled ext4 volume. Only whole copies are safe.
- After a crash during a shortening, mount with Axiom before `e2fsck -fy` runs. Version 1.47.0
  can damage such a file if its tree has nodes outside the inode: some of its blocks go, and the file
  gets a size that covers the rest. It does the same on a volume that only `mke2fs` and `debugfs` wrote
  (tested).
- A shortening leaves the old bytes behind the new end in the last block, and the rule above clears them
  when Axiom grows the file. If another system grows it, that system must clear them. What Linux does
  there is not tested.
- Mounts by Axiom do not show in the volume's mount count and times.
- A new name in an indexed directory needs `drop_index` first. Another system searches the directory slowly
  until `e2fsck -fy` or `-D` runs.
- A crash while a superblock goes home can leave a volume that only Axiom can open. Documentation must
  warn against the mount option `sb=`.
- No file can be created in a directory with a default access list until access lists can be written.

## Plan

All six steps are built. Each was one pull request and needed the one before. It passed `tools/ci.sh
checks` and `tools/ci.sh ext4`, has an entry in `docs/status.md`, and brought the crash cases and mistakes
of what it added. The writer became public in step 5, so no step promised an operation that it lacked. No
dependency was added.

| Step | Content | Done when | Other paths |
| ---: | --- | --- | --- |
| 1 | Read only: feature check, clean or ours, journal checks, scan, `Overlay`, torn superblock. The result is a list of checked images, or a refusal. | Fixtures of `debugfs` journals, with and without Axiom's marks, give the expected list or error | `docs/adr/` (`large_file`), `tools/ext4-images.sh`, `tools/mkext4/fixtures/` |
| 2 | `BlockWrite`, sets, commit, checkpoint, takeover, life of the log, recovery steps 4 to 6, numbers per group, frozen state, `sync`, `Handle`, `set_metadata`, crash device, model, another system. Orphans were `Unsupported` until step 3. | Every cut of a mix of `set_metadata`, sync, and mounts is legal, `e2fsck` agrees, and the mistakes about the log and marks fail | `docs/DESIGN.md` section 10, `docs/ARCHITECTURE.md`, `docs/invariants.md`, `docs/DEVELOPMENT.md` |
| 3 | Freeing blocks, inodes, tree nodes, and attribute blocks, waiting ranges, both orphan forms, places, shortening, `release`, cleanup | An orphan of each kind is finished after a cut at every write, and every block and inode is accounted for | `docs/invariants.md` |
| 4 | Allocation, both computed bitmaps, extents, `write`, growing, reserve, `stats` | The file part of the fixed mix passes, also on a full disk, within credits and visits | `tools/mkext4/` (uninitialized groups, unwritten extents) |
| 5 | Scans, create, link, remove, rename, symbolic links, `drop_index`. The writer becomes public. | The whole fixed mix passes, with the tests of places and scans. The fixture `index-1k` loses its index. | None |
| 6 | Random mix, required cuts with `e2fsck` in CI, writing fuzz test, measurements | Image counts are fixed, and times meet their targets or the targets change with a reason | `tools/ext4-images.sh`, `tools/ci.sh`, `docs/DEVELOPMENT.md` |

## Evidence

From 2026-12-29, with e2fsprogs 1.47.0 and 1.47.2, Linux 7.3.9-0-virt of Alpine 3.25.1 in QEMU, and a
trial script that follows this record. This trial came before the library's writer, whose own tests are
described under "Crash tests".

- A simulation in memory ran these rules on four volumes of 8 MiB, with both block sizes and orphan
  forms, and with second crashes. All 108,702 crash states gave a legal tree with every block and inode
  accounted for, 24,752 of them with old records in the log. 184,154 made-up states of another system
  were refused.
- 19 kinds of planted mistakes failed on each volume that they concern.
- `e2fsck -fy` on 341 raw states and `-fn` on 434 recovered ones gave status 0 and legal content. So did
  240 cuts of a first descriptor. 12 more, with an old commit block, gave status 1 and legal content.
- In 32 sessions of Linux, `e2fsck`, `debugfs`, and `tune2fs` on Axiom's volumes, 1,099 crash states
  from their writes gave 250 with only Axiom's work, which opened unchanged, 19 clean ones, and 830 that
  were refused.
- Linux and the script took turns on four volumes, saw each other's files, and Linux recovered the
  script's crashes with their orphans.
- For later work: in 176 states and 14 real cuts, the script's replay of a Linux journal equaled Linux's
  own.

The simulation did not cover trees with nodes outside the inode, dropped indexes, attribute blocks,
overwriting in place, allocation across groups, device errors, and credits. The tests of the library do.

Not verified are other kernel versions, real disks at a power cut, volumes above 2^32 blocks, power cuts
with blocks of 2 KiB, which only the fuzz test writes to, and the time of a call on a real disk.

## Sources and their licenses

All pages were read on 2026-12-29. The rules of ADR 0056 apply: facts only, no copied text or structure,
and no source code of Linux, e2fsprogs, or other GPL implementations.

- *ext4 Data Structures and Algorithms*, Linux kernel documentation, version 7.4.0, GPL-2.0: J
  [journal](https://docs.kernel.org/filesystems/ext4/journal.html), [orphan
  file](https://docs.kernel.org/filesystems/ext4/orphan.html),
  [checksums](https://docs.kernel.org/filesystems/ext4/checksums.html),
  [directories](https://docs.kernel.org/filesystems/ext4/directory.html),
  [inodes](https://docs.kernel.org/filesystems/ext4/inodes.html),
  [extents](https://docs.kernel.org/filesystems/ext4/ifork.html),
  [groups](https://docs.kernel.org/filesystems/ext4/blockgroup.html),
  [descriptors](https://docs.kernel.org/filesystems/ext4/group_descr.html),
  [bitmaps](https://docs.kernel.org/filesystems/ext4/bitmaps.html), and
  [superblock](https://docs.kernel.org/filesystems/ext4/super.html).
- [ext4 General Information](https://docs.kernel.org/admin-guide/ext4.html) for data modes.
- V: [Virtual I/O Device
  1.2](https://docs.oasis-open.org/virtio/virtio/v1.2/csd01/virtio-v1.2-csd01.html), section 5.2, under
  the OASIS IPR policy. The pages do not define the start of the journal checksums, the orphan block's
  checksum, the name hash, or a rule for a torn superblock.
