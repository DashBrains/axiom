# Attribute hash observations

The format pages name a hash field in each attribute entry but give no rule for it. `mkext4`
needs the rule, because `e2fsck` rejects an entry in an attribute block with a wrong hash. The rule
here was found from what e2fsprogs writes for chosen names and values, not from any source code.

The tools are e2fsprogs 1.47.0-2.4~exp1ubuntu4.1 in the pinned `linux/amd64` Ubuntu 24.04 image that
`tools/ext4-images.sh` names. Mount [attribute-hash.sh](attribute-hash.sh) as `/observe.sh` and an
empty directory as `/work`, run `bash /observe.sh`, and its output is
[attribute-hash.tsv](attribute-hash.tsv). The script makes an 8 MiB filesystem with 128-byte inodes,
so that attributes go to a block. It writes each sample with `debugfs ea_set` and reads the block
that `debugfs stat` names. A row holds the stored entry hash and the hash of the whole block.

## What the rows show

| Rows | Observation | Conclusion |
| --- | --- | --- |
| `a`, `b` | One name byte and no value give the byte itself | The hash starts at 0 |
| `ab`, `ba` | `0x61`, `0x62` give `0xC42`. An OR would give `0xC62`. | Shift left by 5, then XOR the byte |
| `wrap` | 11 bytes give `0x8BCD8912`. A shift that drops the high bits would give `0x8A45A92B`. | The shift is a rotation |
| `byte0` to `byte3` | The value byte moves up 8 bits for each position. `0x61` moves up 16 bits. | A value counts as little-endian words. Rotate left by 16, then XOR the word. |
| `word2`, `value-words` | A second word rotates once more, and missing bytes count as 0 | One rotation for each word |
| `order` | The same name has the same hash beside another one | Entries do not affect each other |

These rows all use the prefix 1 and ASCII names. Two more steps of the rule rest on rows of the next
section. `holdout-mixed` and `holdout-system` show that the prefix does not count. `holdout-high-byte`
shows that a name byte counts without a sign.

Every block hash is 0, also with several entries, so `mkext4` writes 0.

## Check with other values

The other steps do not use the `holdout-` rows, so these rows check them. They cover other names,
namespaces, a name of 34 bytes, values of 1 to 62 bytes, an access list with an empty name, and a name
byte above 127. The test in `encode.rs` compares all rows with the function in `mkext4`.
`tools/ext4-images.sh check` lets `e2fsck` judge the hashes in the generated images.
