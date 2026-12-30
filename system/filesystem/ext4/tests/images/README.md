# ext4 volumes made by e2fsprogs

`tools/ext4-images.sh make NEW-DIRECTORY` builds every file here except this one. It runs
[make.sh](../../../../../tools/mkext4/fixtures/make.sh) with e2fsprogs 1.47.0-2.4~exp1ubuntu4.1 for
`linux/amd64` in the Ubuntu 24.04 image
`sha256:2cdbdced2e493da98397988c0b9d4da21e8d4e4294a9bda51ee17d2df95e246a`. Two builds gave the same
bytes for all files. A committed volume is never replaced to make a test pass.

| File | Content |
| --- | --- |
| `NAME.sparse` | The volume without its runs of 16 or more zero bytes. ADR 0056 defines the format. |
| `NAME.list` | What `debugfs` shows for each inode, name, attribute, and nonzero file byte, or the expected mount result |
| `size.index` | Decoded size, records, and file bytes |
| `SHA256SUMS` | Hashes of the files above. `tools/ext4-images.sh check` compares them. |

## Volumes

Each volume starts with `truncate -s SIZE` and this command, with the options of the table added:

```sh
E2FSPROGS_FAKE_TIME=1704067200 mke2fs -q -F -t ext4 \
    -E lazy_itable_init=0,lazy_journal_init=0,root_owner=0:0,hash_seed=11111111-2222-3333-4444-555555555555 \
    -U aaaa1111-bbbb-2222-cccc-3333dddd4444
```

`make.sh` then runs a fixed list of `debugfs` commands for the content. All volumes except the two with pending journal
transactions and the `sb-` files pass `e2fsck -fn` with status 0.

| Volume | Size and options | Content | SHA-256 of the `.sparse` file |
| --- | --- | --- | --- |
| `noble-4k` | `16M`, `-b 4096 -I 256` | Ubuntu 24.04 default. Files, an empty file, a hard link, links of 59 and 60 bytes with and without an attribute block, a FIFO and two device nodes, large owners, times before 1970 and after 2038, attributes in both places, both access lists, an all-hole file, and blocks beyond the file size. `debugfs` cannot create a socket. | `9e6870855b6aad1313f9504d5c3959e4592eca59ec348e0000f3a14d1752dca8` |
| `resolute-4k` | `16M`, `-b 4096 -I 256 -O metadata_csum_seed,orphan_file`, then `tune2fs -U bbbb2222-cccc-3333-dddd-4444eeee5555` | A stored checksum seed that differs from the UUID, and an orphan file | `420576c0acbb96ca6f9ac9072517a70b2cea851cd438ecc9257f8bbe9430b0b4` |
| `index-1k` | `16M`, `-b 1024 -I 256 -O metadata_csum`, then `e2fsck -fyD` | 701 entries in a directory with one interior index level, and a file with extent depth 2 | `a81d37b7ac117707c2e616d629781f4574119c942b777db136518aa2538a5349` |
| `index-nocsum-1k` | `8M`, `-b 1024 -I 256 -O ^metadata_csum`, then `e2fsck -fyD` | The same index without checksums. The names of the first leaf are removed. | `eed7f115d323c966951396337adbb9a40bdf8da84ee3d8182e49cd9eab574bb7` |
| `frag-2k` | `8M`, `-b 2048 -I 256` | An external extent block, and unwritten extents. One lies over bytes of `0xA5`. | `79dce01ff1f6b99626aeefa7752eecd3fe31ea1e6d3ed88847bf74e1a5ff66e8` |
| `old-4k` | `8M`, `-b 4096 -I 128 -O ^metadata_csum,^64bit,^resize_inode,^extra_isize` | No checksums, 32-byte descriptors, 128-byte inodes | `3180e2dac011396a474c3aa6c11de41e37dc359882b65713ca3c8088ec817d8b` |
| `inode128-csum-4k` | `8M`, `-b 4096 -I 128 -O metadata_csum,^64bit,^resize_inode,^extra_isize` | 16-bit checksums of inodes and bitmaps | `5941b983bc06277515a6223045ce595e359cd192d7a6e0a03958d02354dc70f8` |
| `uninit-1k` | `24M`, `-b 1024 -I 256 -O ^metadata_csum,uninit_bg` | CRC16 descriptors in three groups | `6db8367a5a40e2eb516a461710cc1fcac3962168d3648f2f11dae83d29ca6142` |
| `odd-4k` | `8M`, `-b 4096 -I 256 -O verity` | A file with the verity flag and a block-mapped file | `8fc74d393acbffd4116e9143068336461bf2d38a6ef84edf1a8f26d03e2435be` |
| `dirty-4k` | `8M`, `-b 4096 -I 256` | `needs_recovery`, with one committed block in the journal | `5d7c389ae5875e6b0fe68f63a545ccb4c2d17c8e0873a6c49170a9af80459dec` |
| `journal-v3-1k` | `8M`, `-b 1024 -I 256` | A pending checksum-v3 transaction from `debugfs`. The fixture recipe uses `e2fsck` to replay a copy and compares the resulting file bytes. | `e56a4e6f8015ff2a58426666a1aec3a0925a4158f1faf67b027c0dd33b302521` |
| `crash-list-1k` | `8M`, `-b 1024 -I 256 -g 1024 -G 4 -N 1024 -O ^resize_inode` | For the crash tests of the writer. Eight groups, a file with two names and attributes in both places, a fragmented file, and one file each with an access list, the immutable flag, and the append flag. Orphans go to a list. | `9b78ddf91772c8c154c9b245f9723f73ae3dc3da03d5f8b2f8dc69d94dde90db` |
| `crash-list-4k` | `8M`, `-b 4096 -I 256 -g 256 -G 4 -N 1024 -O ^resize_inode` | The same with blocks of 4 KiB | `907b7dda94203e564e5b66ea72eb635cc036574d25c9c075a1de9aacf36f5a27` |
| `crash-file-1k` | `8M`, `-b 1024 -I 256 -g 1024 -G 4 -N 1024 -O metadata_csum_seed,orphan_file` | The same with an orphan file, a stored checksum seed, and room for more descriptors | `700cc4a4dc1fa5b04fda61fbd6c000bbcabef342fc7cac4f1bf44fa1f57a678e` |
| `crash-file-4k` | `8M`, `-b 4096 -I 256 -g 256 -G 4 -N 1024 -O metadata_csum_seed,orphan_file` | The same with blocks of 4 KiB. The journal has an external extent block. | `864c12259f1d36725115be38f5b4dcf0b8c1928aed14f38a1f795d385f8ad5b6` |
| `sb-bigalloc` | `16M`, `-b 4096 -I 256 -O bigalloc` | First 4 KiB. The feature is refused. | `9c58e31f937aee1c048975c9e84ae6f75000fff779ca6062816ef3d8ee4dd36c` |
| `sb-meta_bg` | `16M`, `-b 4096 -I 256 -O meta_bg,^resize_inode` | First 4 KiB. The feature is refused. | `af0de8e3b837eb622d78f1480e7244f091af80059aab1e77560663eb39d078ad` |
| `sb-mmp` | `16M`, `-b 4096 -I 256 -O mmp` | First 4 KiB. The feature is refused. | `7cc5ecaddbf2cf204812b1f45d0f069c5d46e1440672919263983d031e8a1629` |
| `sb-ea_inode` | `16M`, `-b 4096 -I 256 -O ea_inode` | First 4 KiB. The feature is refused. | `02f4022adebda7aa6fd1c68e444ea542f775c480642058e3f3f0961fdd3fff39` |
| `sb-large_dir` | `16M`, `-b 4096 -I 256 -O large_dir` | First 4 KiB. The feature is refused. | `aafedcfb7dad86dd895a922e4923e2e30c9e8a7182adfbb1c74ab0130115060c` |
| `sb-inline_data` | `16M`, `-b 4096 -I 256 -O inline_data` | First 4 KiB. The feature is refused. | `450656bb8e318c7bce013f345b83936d8de3fc43f726d8309c5d9c26f87ae4d9` |
| `sb-encrypt` | `16M`, `-b 4096 -I 256 -O encrypt` | First 4 KiB. The feature is refused. | `106fce8527d7c1b65cb9b4bd4cc91b85cc39e25838fe628d720cfb8b3fd22b10` |
| `sb-casefold` | `16M`, `-b 4096 -I 256 -O casefold` | First 4 KiB. The feature is refused. | `30e6f3ae1d7dccc41381ab4e951de9db29a58a24811569323ac3b2912e839218` |
| `sb-ext3` | `8M`, `mke2fs -t ext3 -b 4096` with the same `-E` and `-U` | First 4 KiB. `extent` is missing. | `bc17bdf2303c32c60f47777e5579518cef14df7190f8474f8255f0a2e238cc43` |
| `sb-journal_dev` | `8M`, `mke2fs -b 4096 -O journal_dev -E hash_seed=... -U ...` | First 4 KiB. `filetype` and `extent` are missing. | `9e41ad64aa35ee362ba04f7a792f83e4662a1193b956e140447b11fd6b7d8275` |

## Bytes that the script sets

`debugfs` writes some times from the real clock. The script replaces them, so they do not show what
the tools wrote.

- The superblock's write time and last check get a fixed value with `debugfs ssv`, which also
  corrects its checksum.
- `dirty-4k` has a commit block in its journal. Its seconds and nanoseconds, 12 bytes at `0x30`, get
  a fixed value. That journal has no checksums, and the reader does not open it.
- `journal-v3-1k` gets the same commit time. The script checks the original commit checksum and
  computes a new one over the normalized block.
