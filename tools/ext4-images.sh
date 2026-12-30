#!/usr/bin/env bash
# Compare mkext4 images with e2fsprogs. Compatible with bash 3.2.
set -euo pipefail
export LC_ALL=C TZ=UTC

fail() {
    echo "ext4-images.sh: $*" >&2
    exit 1
}

require_e2fsprogs() {
    local version
    for tool in e2fsck dumpe2fs debugfs; do
        command -v "$tool" >/dev/null ||
            fail "install e2fsprogs 1.47.0 or later (missing $tool)"
    done
    version="$(e2fsck -V 2>&1)"
    if ! awk '
        NR == 1 && $1 == "e2fsck" && $2 ~ /^[0-9]+\.[0-9]+\.[0-9]+$/ {
            split($2, n, ".")
            ok = n[1] > 1 || (n[1] == 1 && n[2] >= 47)
        }
        END { exit !ok }
    ' <<<"$version"; then
        fail "e2fsprogs 1.47.0 or later is required ($version)"
    fi
}

hex_bytes() {
    od -An -v -tx1 | tr -d ' \n'
}

verify_inode() {
    local image="$1" row="$2" number kind mode generation user group size links time first length
    read -r number kind mode generation user group size links time first length <<<"$row"

    local stat extent
    stat="$(debugfs -R "stat <$number>" "$image")"
    if [[ "$length" == 1 ]]; then
        extent="(0):$first"
    else
        extent="(0-$((length - 1))):$first-$((first + length - 1))"
    fi

    if ! awk -v inode="$number" -v kind="$kind" -v mode="$mode" \
        -v generation="$generation" -v user="$user" -v group="$group" \
        -v size="$size" -v links="$links" -v time="0x$time:00000000" -v extent="$extent" '
        $1 == "Inode:" { identity = ($2 == inode && $4 == kind && $6 == mode && $8 == "0x80000") }
        $1 == "Generation:" { gen = ($2 == generation) }
        $1 == "User:" { owner = ($2 == user && $4 == group && $8 == size) }
        $1 == "Links:" { linked = ($2 == links) }
        $1 ~ /^(a|c|m|cr)time:$/ { times[$1] = ($2 == time) }
        $1 == "File" && $2 == "ACL:" { no_acl = ($3 == 0) }
        $0 == "EXTENTS:" { getline; allocation = ($0 == extent) }
        END { exit !(identity && gen && owner && linked && allocation && no_acl &&
                      times["atime:"] && times["ctime:"] && times["mtime:"] && times["crtime:"]) }
    ' <<<"$stat"; then
        fail "$image inode $number differs from $row"$'\n'"$stat"
    fi
    local attributes
    attributes="$(debugfs -R "ea_list <$number>" "$image")"
    [[ -z "$attributes" ]] ||
        fail "$image inode $number has unexpected attributes"
}

verify_directory() {
    local image="$1" list="$2" number="$3" entries want actual
    entries="$(debugfs -R "ls -p <$number>" "$image")"
    want="$(awk -v number="$number" '$1 == "dir" && $2 == number' "$list")"
    actual="$(
        while IFS=/ read -r _ child _ _ _ name _; do
            [[ -n "$child" ]] || continue
            printf 'dir %s %s %s\n' "$number" "$child" "$(printf '%s' "$name" | hex_bytes)"
        done <<<"$entries"
    )"
    [[ "$actual" == "$want" ]] || fail "$image directory $number differs from the manifest"
}

verify_journal() {
    local image="$1" list="$2" bytes="$3" dump="journal.dump" prefix remainder
    debugfs -R "dump <8> $dump" "$image"
    check_space
    [[ "$(wc -c <"$dump" | tr -d ' ')" == "$bytes" ]] ||
        fail "$image journal has the wrong size"
    prefix="$(od -An -N 68 -v -tx1 "$dump" | tr -d ' \n')"
    [[ "journal $prefix" == "$(awk '$1 == "journal"' "$list")" ]] ||
        fail "$image journal header differs from the manifest"
    remainder="$(od -An -j 68 -tx1 "$dump" | tr -d ' 0*\n')"
    [[ -z "$remainder" ]] || fail "$image journal has data after its header"
    rm -- "$dump"
}

check_space() {
    local used
    used="$(du -sk . | awk 'NR == 1 {print $1}')"
    ((used <= 256 * 1024)) || fail "image check directory exceeds 256 MiB"
}

verify_images() {
    require_e2fsprogs

    local size image list header features row number
    local expected="has_journal ext_attr filetype extent 64bit flex_bg sparse_super large_file huge_file dir_nlink extra_isize metadata_csum"
    for size in 1024 2048 4096; do
        image="empty-$size.img"
        list="empty-$size.list"
        check_space
        e2fsck -fn "$image"
        header="$(dumpe2fs -h "$image")"
        features="$(awk '/^Filesystem features:/ { $1 = $2 = ""; sub(/^ +/, ""); print }' <<<"$header")"
        [[ "$features" == "$expected" ]] || fail "$image has unexpected features ($features)"
        [[ "$(awk '/^Total journal blocks:/ { print $4 }' <<<"$header")" == 1024 ]] ||
            fail "$image does not have 1024 journal blocks"

        for number in 2 8 11; do
            row="$(awk -v number="$number" '
                $1 == "inode" && $2 == number { matches++; print }
                END { exit (matches != 1) }
            ' "$list")" || fail "$list must have one row for inode $number"
            verify_inode "$image" "${row#inode }"
        done
        verify_directory "$image" "$list" 2
        verify_directory "$image" "$list" 11
        verify_journal "$image" "$list" "$((size * 1024))"
        check_space

        if [[ "$size" == 4096 ]]; then
            # Damage only the superblock checksum of a copy of the verified image.
            cp -- "$image" bad-checksum.img
            dd if=/dev/zero of=bad-checksum.img bs=1 seek=2044 count=4 conv=notrunc 2>/dev/null
            check_space
            if e2fsck -fn bad-checksum.img >bad-checksum.log 2>&1; then
                fail "e2fsck accepted an image with a damaged checksum"
            fi
            awk '/[Cc]hecksum does not match/ { found = 1 } END { exit !found }' bad-checksum.log ||
                fail "e2fsck failed without reporting the damaged checksum"
            rm -- bad-checksum.img bad-checksum.log
        fi
        rm -- "$image" "$list"
    done
}

if [[ "${BASH_SOURCE[0]}" != "$0" ]]; then
    return
fi
if [[ "$#" != 1 || "$1" != check ]]; then
    echo "usage: $0 check" >&2
    exit 2
fi

repo_root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$repo_root"
host="$(uname -s)"
case "$host" in
    Linux) require_e2fsprogs ;;
    Darwin)
        command -v docker >/dev/null || fail "install Docker to run e2fsprogs in Ubuntu"
        docker info --format '{{.ServerVersion}}' >/dev/null 2>&1 ||
            fail "start Docker to run e2fsprogs in the Ubuntu container"
        ;;
    *) fail "the image check supports Linux and macOS" ;;
esac

mkdir -p target
work="$(mktemp -d "$repo_root/target/ext4.XXXXXX")"
trap 'rm -rf -- "$work"' EXIT
for size in 1024 2048 4096; do
    cargo run --locked --quiet -p mkext4 -- empty "$size" "$work/empty-$size.img" >"$work/empty-$size.list"
done

if [[ "$host" == Darwin ]]; then
    ubuntu=ubuntu@sha256:2cdbdced2e493da98397988c0b9d4da21e8d4e4294a9bda51ee17d2df95e246a
    docker run --rm --platform linux/amd64 \
        --mount "type=bind,source=$work,target=/images" \
        --mount "type=bind,source=$repo_root/tools/ext4-images.sh,target=/check.sh,readonly" \
        --workdir /images "$ubuntu" bash -c 'source /check.sh; verify_images'
else
    cd "$work"
    verify_images
fi
