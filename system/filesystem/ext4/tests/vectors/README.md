# ext4 checksum inputs

These files contain byte ranges from images that e2fsprogs 1.47.0 built and
`e2fsck -fn` accepted. Each checksum under test comes from the same image as
its input. No full image is needed for these tests.

The 2 KiB images used 256-byte inodes and an 8 MiB device. The container was
the linux/amd64 Ubuntu 24.04 image with digest
`sha256:2cdbdced2e493da98397988c0b9d4da21e8d4e4294a9bda51ee17d2df95e246a`.
The creation environment set `E2FSPROGS_FAKE_TIME=1704067200`.

```sh
truncate -s 8M image
mke2fs -q -F -t ext4 -b 2048 -I 256 -O "$features" -U "$uuid" \
    -E lazy_itable_init=0,lazy_journal_init=0,hash_seed=11111111-2222-3333-4444-555555555555 image
```

The UUID-seed image used `features=metadata_csum` and
`uuid=aaaa1111-bbbb-2222-cccc-3333dddd4444`. The stored-seed image used
`features=metadata_csum,metadata_csum_seed` and
`uuid=cccc3333-dddd-4444-eeee-5555ffff6666`. After loading the files and
optimizing the directories, `tune2fs -U bbbb2222-cccc-3333-dddd-4444eeee5555`
changed that image's UUID while preserving its seed.

The debugfs commands wrote an empty file to `/extents`, set its generation
to 305419896, called `fallocate` for each of logical blocks 0, 2, 4, 6, and 8,
set its size to 20,480 bytes, and set `user.test` to 1,024 ASCII `A` bytes
with `ea_set -f`. The commands then created `/indexed` and wrote empty files
named `name-000` through `name-399` inside it. `e2fsck -fyD` indexed the
directory and `e2fsck -fn` verified the final images.

The `uuid-seed.bin` and `stored-seed.bin` vectors concatenate the primary
superblock, the group 0 descriptor, its first 256 inode bitmap bytes, inode
12, inode 13, and four full blocks. The blocks are the file's first external
extent block, its attribute block, the index root, and the leaf named by
the first index entry.

The legacy vectors concatenate the 16 UUID bytes and the group 1 descriptor
from an 8 MiB image with 1 KiB blocks, 1,024 blocks per group, 128-byte
inodes, and `-O '^metadata_csum,uninit_bg'`. The 32-byte variant adds
`^64bit`. The short vector contains the UUID, group 0 descriptor, first 256
inode bitmap bytes, and root inode on an 8 MiB image with 4 KiB blocks,
128-byte inodes, and `-O 'metadata_csum,^64bit,^resize_inode,^extra_isize'`.
All three use the same UUID as the UUID-seed image.

The reserved-inode vector extracts inode 1 from the UUID-seed image. The
record has 256 bytes and an extra inode size of zero. The descriptor32 vector
extracts the group 1 descriptor from an 8 MiB image with 1 KiB blocks,
1,024 blocks per group, and
`-O 'metadata_csum,^64bit,^resize_inode'`. It uses the same UUID.
