#!/usr/bin/env bash
# Observe the stored attribute hashes from e2fsprogs. Run in the pinned
# fixture image with this file mounted as /observe.sh and /work writable.
set -euo pipefail
export LC_ALL=C TZ=UTC E2FSPROGS_FAKE_TIME=1704067200
cd /work
truncate -s 8M hash.img
mke2fs -q -F -t ext4 -b 4096 -I 128 -O '^extra_isize,^resize_inode' \
    -U aaaa1111-bbbb-2222-cccc-3333dddd4444 hash.img >mke2fs.log 2>&1
: >empty

probe() {
    local role="$1" index=0 spec name value block
    shift
    printf '%s\n' 'write empty /sample' >commands
    for spec in "$@"; do
        name="${spec%%:*}"
        value="${spec#*:}"
        perl -e 'print pack("H*", $ARGV[0])' "$value" >"value-$index"
        printf 'ea_set -r -f value-%d /sample %s\n' "$index" "$name" >>commands
        index=$((index + 1))
    done
    debugfs -w -f commands hash.img >debugfs.stdout 2>debugfs.stderr
    awk 'NR == 1 && $1 == "debugfs" { ok = 1 } END { exit !(ok && NR == 1) }' debugfs.stderr
    block="$(debugfs -R 'stat /sample' hash.img 2>debugfs.stderr | awk '/^File ACL:/ {print $3}')"
    ((block > 0))
    dd if=hash.img of=attribute.block bs=4096 skip="$block" count=1 status=none
    perl -e '
        use strict;
        use warnings;
        my $role = shift;
        open my $fh, "<:raw", "attribute.block" or die $!;
        my $bytes = do { local $/; <$fh> };
        my $block_hash = unpack("V", substr($bytes, 12, 4));
        for (my $at = 32; substr($bytes, $at, 4) ne "\0\0\0\0";) {
            my ($len, $prefix, $offset, $inode, $size, $hash) = unpack("CCvVVV", substr($bytes, $at, 16));
            die "external value inode" if $inode;
            my $name = substr($bytes, $at + 16, $len);
            my $value = $size ? unpack("H*", substr($bytes, $offset, $size)) : "-";
            printf "%s %d %s %s %08x %08x\n", $role, $prefix, $len ? unpack("H*", $name) : "-", $value, $hash, $block_hash;
            $at += 16 + (($len + 3) & ~3);
        }
    ' "$role"
    debugfs -w -R 'rm /sample' hash.img >debugfs.stdout 2>debugfs.stderr
    awk 'NR == 1 && $1 == "debugfs" { ok = 1 } END { exit !(ok && NR == 1) }' debugfs.stderr
}

printf '%s\n' '# case prefix name-hex value-hex entry-hash block-hash'
probe a user.a:
probe b user.b:
probe ab user.ab:
probe ba user.ba:
probe wrap user.abcdefghijk:
probe byte0 user.a:01
probe byte1 user.a:0001
probe byte2 user.a:000001
probe byte3 user.a:00000001
probe word2 user.a:0000000001
probe order user.a: user.b:
probe value-words user.abcdefghijk:0123456789abcd
probe holdout-one user.quantum:00ff01020304ff
probe holdout-mixed user.z:ffff0000 user.extent:0f1e2d3c4b5a6879 trusted.cache:dead
probe holdout-lengths user.k:80 user.kk:8001 user.kkk:800102 user.kkkk:80010203 user.kkkkk:8001020304
probe holdout-long user.a-much-longer-name.with_punctuation:"$(printf 'c3%.0s' {1..61})7e"
probe holdout-system system.posix_acl_access:01000000010007000400050020000500
# A name byte above 127 shows that the bytes are not sign-extended.
probe holdout-high-byte user.$'\xe9':
