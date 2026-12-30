#!/usr/bin/env bash
# Prepare deterministic volumes using only the tools in the pinned image.
set -euo pipefail
# shellcheck source=tools/ext4-images.sh
source /check.sh
# shellcheck source=tools/mkext4/fixtures/list.sh
source /recipe/list.sh

export E2FSPROGS_FAKE_TIME=1704067200
uuid=aaaa1111-bbbb-2222-cccc-3333dddd4444
hash_seed=11111111-2222-3333-4444-555555555555
extended="lazy_itable_init=0,lazy_journal_init=0,root_owner=0:0,hash_seed=$hash_seed"

format_volume() {
    local name="$1" capacity="$2" size="$3"
    shift 3
    truncate -s "$capacity"M "$name.img"
    mke2fs -q -F -t ext4 -b "$size" -E "$extended" -U "$uuid" "$@" "$name.img"
}

write_commands() {
    local image="$1" commands="$2"
    if ! debugfs -w -f "$commands" "$image" >debugfs.stdout 2>debugfs.stderr ||
        ! awk 'NR == 1 && $1 == "debugfs" { ok = 1 } END { exit !(ok && NR == 1) }' debugfs.stderr; then
        cat debugfs.stdout debugfs.stderr >&2
        fail "debugfs could not populate $image"
    fi
}

optimize() {
    local image="$1" result=0
    e2fsck -fyD "$image" >optimize.log 2>&1 || result=$?
    if ((result > 1)); then
        cat optimize.log >&2
        fail "e2fsck could not index $image"
    fi
}

normalize() {
    printf '%s\n' 'ssv wtime 20240101000000' 'ssv lastcheck 20240101000000' >normalize.commands
    write_commands "$1" normalize.commands
}

noble() {
    format_volume noble-4k 16 4096 -I 256
    {
        echo 'mkdir /tree'
        echo 'write message /tree/message'
        echo 'ln /tree/message /hard-link'
        echo 'sif /tree/message links_count 2'
        echo 'sif /tree/message uid 65543'
        echo 'sif /tree/message gid 131081'
        echo 'sif /tree/message ctime 19691231235944'
        echo 'sif /tree/message mtime 20380119031408'
        echo 'write empty /empty'
        echo "symlink /fast $(printf 'x%.0s' {1..59})"
        echo "symlink /long $(printf 'x%.0s' {1..60})"
        echo "symlink /fast-attr $(printf 'y%.0s' {1..59})"
        echo "symlink /long-attr $(printf 'y%.0s' {1..60})"
        echo 'ea_set -f payload /fast-attr user.external'
        echo 'ea_set -f payload /long-attr user.external'
        echo 'mknod pipe p'
        echo 'mknod char c 42 7'
        echo 'mknod block b 259 19'
        echo 'ea_set /tree/message user.small value'
        echo 'ea_set /tree/message user.empty ""'
        echo 'ea_set -f payload /tree/message user.block'
        echo 'ea_set -r -f acl /tree system.posix_acl_access'
        echo 'ea_set -r -f acl /tree system.posix_acl_default'
        echo 'write empty /all-hole'
        echo 'sif /all-hole size 8192'
        echo 'write message /past-end'
        echo 'fallocate /past-end 3 3'
    } >noble.commands
    write_commands noble-4k.img noble.commands
}

indexed() {
    local name="$1" capacity="$2" features="$3" filler index links=701
    format_volume "$name" "$capacity" 1024 -I 256 -O "$features"
    printf -v filler '%0225d' 0
    {
        echo 'mkdir /index'
        echo 'write message /shared'
        for ((index = 0; index < 700; index++)); do
            if ((index != 0 && index % 4 == 0)); then
                echo 'expand_dir /index'
            fi
            printf 'ln /shared /index/name-%03d-%s\n' "$index" "$filler"
        done
        echo "sif /shared links_count $links"
        if [[ "$name" == index-1k ]]; then
            echo 'write message /fragmented'
            for index in $(seq 2 2 690); do
                echo "fallocate /fragmented $index $index"
            done
            echo 'sif /fragmented size 707584'
        fi
    } >index.commands
    write_commands "$name.img" index.commands
    optimize "$name.img"
    if [[ "$name" == index-nocsum-1k ]]; then
        debugfs_read 'dump /index index.dump' "$name.img"
        dd if=index.dump of=directory.dump bs=1024 skip=1 count=1 status=none
        directory_records 0 | perl -ane 'print "unlink /index/", pack("H*", $F[4]), "\n"' >remove.commands
        rm -- index.dump directory.dump
        local removed
        removed="$(wc -l <remove.commands)"
        ((removed > 0)) || fail "first index leaf was empty before unlinking"
        printf 'sif /shared links_count %s\n' "$((links - removed))" >>remove.commands
        write_commands "$name.img" remove.commands
    fi
}

fragmented() {
    format_volume frag-2k 8 2048 -I 256
    {
        echo 'write message /fragmented'
        for block in 2 4 6 8 10 12; do
            echo "fallocate /fragmented $block $block"
        done
        echo 'sif /fragmented size 26624'
    } >frag.commands
    write_commands frag-2k.img frag.commands
    local block
    block="$(debugfs_read 'bmap /fragmented 2' frag-2k.img)"
    [[ "$block" == *' (uninit)' ]] || fail "fragmented fixture lost its unwritten extent"
    printf 'zap_block -p 165 %s\n' "${block%% *}" >stale.commands
    write_commands frag-2k.img stale.commands
}

odd() {
    format_volume odd-4k 8 4096 -I 256 -O verity
    {
        echo 'write message /verified'
        echo 'sif /verified flags 0x180000'
        echo 'feature -extent'
        echo 'write message /mapped'
        echo 'feature extent'
    } >odd.commands
    write_commands odd-4k.img odd.commands
}

dirty() {
    format_volume dirty-4k 8 4096 -I 256
    printf '%s\n' 'write message /dirty' >dirty-file.commands
    write_commands dirty-4k.img dirty-file.commands
    normalize dirty-4k.img
    local block
    block="$(debugfs_read 'bmap /dirty 0' dirty-4k.img)"
    dd if=message of=journal-data bs=4096 count=1 conv=sync status=none
    printf '%s\n' 'journal_open' "journal_write -b $block journal-data" 'journal_close' >journal.commands
    write_commands dirty-4k.img journal.commands
    normalize dirty-4k.img
    fix_commit_time dirty-4k.img
    dumpe2fs -h dirty-4k.img | awk '/Filesystem features:/ && /needs_recovery/ { found=1 } END { exit !found }'
}

foreign_journal() {
    local name=journal-v3-1k size=1024 target header commit
    format_volume "$name" 8 "$size" -I 256
    printf '%s\n' 'write message /dirty' >foreign-file.commands
    write_commands "$name.img" foreign-file.commands
    normalize "$name.img"
    target="$(debugfs_read 'bmap /dirty 0' "$name.img")"
    printf 'updated by debugfs journal\n' >foreign-data
    dd if=foreign-data of=journal-data bs="$size" count=1 conv=sync status=none
    printf '%s\n' 'journal_open -c -v 3' "journal_write -b $target journal-data" 'journal_close' >foreign-journal.commands
    write_commands "$name.img" foreign-journal.commands
    normalize "$name.img"
    header="$(debugfs_read 'bmap <8> 0' "$name.img")"
    commit="$(debugfs_read 'bmap <8> 3' "$name.img")"
    perl /recipe/journal-time.pl "$name.img" "$size" "$header" "$commit" "$E2FSPROGS_FAKE_TIME"
    verify_foreign_journal "$name.img" foreign-data
}

# debugfs stamps the commit block with the real clock. Set it to the time of the
# other fields. This journal has no checksums. Its fields are big-endian: the
# magic, block type 2, and at 0x30 the seconds (64 bits) and nanoseconds.
fix_commit_time() {
    perl -e '
        use strict;
        use warnings;
        open my $image, "+<:raw", $ARGV[0] or die $!;
        my $found = 0;
        for (my $at = 0; $at < -s $image; $at += 4096) {
            seek $image, $at, 0 or die $!;
            read($image, my $head, 8) == 8 or die $!;
            next if $head ne pack("NN", 0xC03B3998, 2);
            seek $image, $at + 0x30, 0 or die $!;
            print {$image} pack("Q>N", $ARGV[1], 0) or die $!;
            $found++;
        }
        close $image or die $!;
        die "expected one commit block, found $found\n" if $found != 1;
    ' "$1" "$E2FSPROGS_FAKE_TIME"
}

# Small groups in flexible groups of 4. The journal takes 1024 blocks.
crash() {
    local size="$1" group="$2" form name features
    for form in list file; do
        name="crash-$form-$((size / 1024))k"
        features='^resize_inode'
        if [[ "$form" == file ]]; then
            features='metadata_csum_seed,orphan_file'
        fi
        format_volume "$name" 8 "$size" -I 256 -g "$group" -G 4 -N 1024 -O "$features"
        {
            echo 'mkdir /tree'
            echo 'mkdir /tree/below'
            echo 'write message /tree/message'
            echo 'ln /tree/message /tree/below/linked'
            echo 'sif /tree/message links_count 2'
            echo 'ea_set /tree/message user.small value'
            echo 'ea_set -f payload /tree/message user.block'
            echo 'write empty /empty'
            echo "symlink /short $(printf 'x%.0s' {1..59})"
            echo "symlink /long $(printf 'x%.0s' {1..60})"
            echo 'mknod char c 42 7'
            echo 'write message /fragmented'
            for index in 2 4 6 8 10 12; do
                echo "fallocate /fragmented $index $index"
            done
            echo "sif /fragmented size $((size * 13))"
            echo 'write message /listed'
            echo 'ea_set -r -f acl /listed system.posix_acl_access'
            echo 'write message /fixed'
            echo 'sif /fixed flags 0x80010'
            echo 'write message /append'
            echo 'sif /append flags 0x80020'
        } >crash.commands
        write_commands "$name.img" crash.commands
    done
}

superblocks() {
    local name extra
    for name in bigalloc meta_bg mmp ea_inode large_dir inline_data encrypt casefold; do
        extra="$name"
        if [[ "$name" == meta_bg ]]; then
            extra="meta_bg,^resize_inode"
        fi
        format_volume "sb-$name" 16 4096 -I 256 -O "$extra"
    done
    truncate -s 8M sb-ext3.img
    mke2fs -q -F -t ext3 -b 4096 -E "$extended" -U "$uuid" sb-ext3.img
    truncate -s 8M sb-journal_dev.img
    mke2fs -q -F -b 4096 -O journal_dev -E "hash_seed=$hash_seed" -U "$uuid" sb-journal_dev.img
}

require_e2fsprogs
: >empty
printf 'content from e2fsprogs fixtures\n' >message
head -c 512 /dev/zero | tr '\0' X >payload
printf '\1\0\0\0\1\0\7\0\4\0\5\0\40\0\5\0' >acl

noble
format_volume resolute-4k 16 4096 -I 256 -O metadata_csum_seed,orphan_file
printf '%s\n' 'write message /seed' 'ea_set -f payload /seed user.external' >seed.commands
write_commands resolute-4k.img seed.commands
tune2fs -U bbbb2222-cccc-3333-dddd-4444eeee5555 resolute-4k.img
indexed index-1k 16 metadata_csum
indexed index-nocsum-1k 8 '^metadata_csum'
fragmented
format_volume old-4k 8 4096 -I 128 -O '^metadata_csum,^64bit,^resize_inode,^extra_isize'
format_volume inode128-csum-4k 8 4096 -I 128 -O 'metadata_csum,^64bit,^resize_inode,^extra_isize'
format_volume uninit-1k 24 1024 -I 256 -O '^metadata_csum,uninit_bg'
printf '%s\n' 'write message /plain' >plain.commands
for name in old-4k inode128-csum-4k uninit-1k; do
    write_commands "$name.img" plain.commands
done
odd
dirty
foreign_journal
crash 1024 1024
crash 4096 256
superblocks

: >/output/size.index
for raw in *.img; do
    name="${raw%.img}"
    if [[ "$name" != dirty-4k && "$name" != journal-v3-1k && "$name" != sb-journal_dev ]]; then
        normalize "$raw"
    fi
    case "$name" in
        sb-*) dd if="$raw" of=prefix bs=4096 count=1 status=none; input=prefix ;;
        dirty-4k|journal-v3-1k) input="$raw" ;;
        *) e2fsck -fn "$raw"; input="$raw" ;;
    esac
    perl /recipe/sparse.pl "$input" "/output/$name.sparse" >>/output/size.index
    case "$name" in
        sb-*) printf '%s\n' 'mount unsupported' >/output/"$name.list" ;;
        dirty-4k|journal-v3-1k) printf '%s\n' 'mount needs-recovery' >/output/"$name.list" ;;
        *) list_fixture "$raw" >/output/"$name.list" ;;
    esac
    check_space
done

cd /output
sha256sum -- size.index *.sparse *.list >SHA256SUMS
