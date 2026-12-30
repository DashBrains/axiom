#!/usr/bin/env bash
# Compare mkext4 images with e2fsprogs, and let e2fsck recover the disks of the
# ext4 crash tests. Or build the committed volumes of the ext4 tests with "make".
# Compatible with bash 3.2.
set -euo pipefail
export LC_ALL=C TZ=UTC

fail() {
    echo "ext4-images.sh: $*" >&2
    exit 1
}

require_e2fsprogs() {
    local version tool
    for tool in e2fsck dumpe2fs debugfs; do
        command -v "$tool" >/dev/null ||
            fail "install e2fsprogs 1.47.0 or later (missing $tool)"
    done
    version="$(e2fsck -V 2>&1)"
    if ! awk '
        NR == 1 && $1 == "e2fsck" && $2 ~ /^[0-9]+\.[0-9]+(\.[0-9]+)?$/ {
            split($2, n, ".")
            ok = n[1] > 1 || (n[1] == 1 && n[2] >= 47)
        }
        END { exit !ok }
    ' <<<"$version"; then
        fail "e2fsprogs 1.47.0 or later is required ($version)"
    fi
}

debugfs_read() {
    local request="$1" image="$2"
    if ! debugfs -R "$request" "$image" 2>debugfs.stderr ||
        ! awk '
            NR == 1 && $1 == "debugfs" && $2 ~ /^[0-9]+\.[0-9]+(\.[0-9]+)?$/ { banner = 1 }
            END { exit !(banner && NR == 1) }
        ' debugfs.stderr; then
        cat debugfs.stderr >&2
        fail "$image debugfs rejected $request"
    fi
}

hex_bytes() {
    od -An -v -tx1 | tr -d ' \n'
}

verify_inode() {
    local image="$1" list="$2" row="$3"
    local number kind mode generation user group size links flags acl major minor atime ctime mtime crtime
    read -r number kind mode generation user group size links flags acl major minor atime ctime mtime crtime <<<"$row"
    local stat
    stat="$(debugfs_read "stat <$number>" "$image")"
    if ! awk -v inode="$number" -v kind="$kind" -v mode="$mode" -v flags="$flags" \
        -v generation="$generation" -v user="$user" -v group="$group" \
        -v size="$size" -v links="$links" -v acl="$acl" -v device="$major:$minor" \
        -v a="0x$atime" -v c="0x$ctime" -v m="0x$mtime" -v cr="0x$crtime" '
        $1 == "Inode:" {
            identity = ($2 == inode && $4 == kind && $(NF-2) == mode && $NF == flags)
        }
        $1 == "Generation:" { gen = ($2 == generation) }
        $1 == "User:" { owner = ($2 == user && $4 == group && $8 == size) }
        $1 == "Links:" { linked = ($2 == links) }
        $1 ~ /^(a|c|m|cr)time:$/ { times[$1] = $2 }
        $1 == "File" && $2 == "ACL:" { attr = ($3 == acl) }
        /Device major\/minor number:/ { dev = ($(NF-2) == device) }
        END { exit !(identity && gen && owner && linked && attr &&
                      (!(kind == "character" || kind == "block") || dev) &&
                      times["atime:"] == a && times["ctime:"] == c &&
                      times["mtime:"] == m && times["crtime:"] == cr) }
    ' <<<"$stat"; then
        fail "$image inode $number differs from $row"$'\n'"$stat"
    fi

    local extents actual want
    want="$(awk -v number="$number" '$1 == "extent" && $2 == number' "$list")"
    if [[ "$flags" == 0x80000 ]]; then
        extents="$(debugfs_read "extents <$number>" "$image")"
        actual="$(awk -v number="$number" '
            NR == 1 && $1 == "Level" { header = 1 }
            NR > 1 {
                gsub(/\/[[:space:]]+/, "/")
                split($1, level, "/")
                if (level[1] == level[2])
                    print "extent", number, $3, $6, $9, ($10 == "Uninit" ? "unwritten" : "data")
            }
            END { exit !header }
        ' <<<"$extents")"
        [[ "$actual" == "$want" ]] || fail "$image inode $number extents differ from the manifest"
    else
        [[ -z "$want" ]] || fail "$list contains extents for inode $number"
    fi

    verify_attributes "$image" "$list" "$number"
    if [[ "$kind" == directory ]]; then
        verify_directory "$image" "$list" "$number"
    elif [[ "$kind" == symlink && "$flags" == 0x0 ]]; then
        want="$(single_row "$list" link "$number")"
        actual="$(awk -F '"' '/^Fast link dest:/ { print $2 }' <<<"$stat")"
        [[ "$(printf '%s' "$actual" | hex_bytes)" == "$want" ]] ||
            fail "$image inline link $number differs from the manifest"
    elif [[ "$number" == 8 ]]; then
        verify_journal "$image" "$list" "$size"
    elif [[ "$kind" == regular || "$kind" == symlink ]]; then
        if ((size <= 1024 * 1024)); then
            want="$(single_row "$list" data "$number")"
            debugfs_read "dump <$number> file.dump" "$image"
            actual="$(hex_bytes <file.dump)"
            [[ "${actual:--}" == "$want" ]] ||
                fail "$image file $number differs from the manifest"
            rm -- file.dump
        else
            verify_windows "$image" "$list" "$row"
        fi
    fi
}

single_row() {
    local list="$1" tag="$2" number="$3"
    awk -v tag="$tag" -v number="$number" '
        $1 == tag && $2 == number && NF == 3 { print $3; matches++ }
        END { exit (matches != 1) }
    ' "$list" || fail "$list must have one $tag row for inode $number"
}

verify_attributes() {
    local image="$1" list="$2" number="$3" actual want rows name expected
    actual="$(debugfs_read "ea_list <$number>" "$image")"
    actual="$(awk '/^  [^ ]+ \(/ {print $1}' <<<"$actual" | sort)"
    want="$(awk -v n="$number" '$1 == "attribute" && $2 == n { print $3 }' "$list" | sort)"
    [[ "$actual" == "$want" ]] || fail "$image inode $number attribute names differ from the manifest"
    rows="$(awk -v n="$number" '$1 == "attribute" && $2 == n { print $3, $4 }' "$list")"
    [[ -n "$rows" ]] || return 0

    while read -r name expected; do
        debugfs_read "ea_get -r -f attribute.dump <$number> $name" "$image"
        actual="$(hex_bytes <attribute.dump)"
        [[ "${actual:--}" == "$expected" ]] ||
            fail "$image inode $number attribute $name differs from the manifest"
        rm -- attribute.dump
    done <<<"$rows"
}

verify_directory() {
    local image="$1" list="$2" number="$3" want actual
    want="$(awk -v number="$number" '$1 == "dir" && $2 == number' "$list")"
    [[ -n "$want" ]] || fail "$list has no entries for directory $number"
    debugfs_read "dump <$number> directory.dump" "$image"
    actual="$(directory_records "$number")"
    [[ "$actual" == "$want" ]] || fail "$image directory $number differs from the manifest"
    rm -- directory.dump
}

directory_records() {
    local number="$1"
    # A dump preserves names containing newlines and invalid UTF-8. Parse
    # the raw records without interpreting the name bytes as text.
    od -An -v -t u1 directory.dump | awk -v number="$number" '
        { for (i = 1; i <= NF; i++) byte[n++] = $i }
        END {
            for (at = 0; at < n; at += len) {
                inode = byte[at] + 256 * byte[at+1] + 65536 * byte[at+2] + 16777216 * byte[at+3]
                len = byte[at+4] + 256 * byte[at+5]
                name = byte[at+6]
                kind = byte[at+7]
                if (len < 8 || at + len > n || (inode && name > len - 8)) exit 1
                if (!inode) continue
                printf "dir %s %s %s ", number, inode, kind
                for (i = 0; i < name; i++) printf "%02x", byte[at+8+i]
                printf "\n"
            }
        }
    '
}

verify_journal() {
    local image="$1" list="$2" bytes="$3" prefix remainder
    debugfs_read "dump <8> journal.dump" "$image"
    check_space
    [[ "$(wc -c <journal.dump | tr -d ' ')" == "$bytes" ]] ||
        fail "$image journal has the wrong size"
    prefix="$(od -An -N 68 -v -tx1 journal.dump | tr -d ' \n')"
    [[ "journal $prefix" == "$(awk '$1 == "journal"' "$list")" ]] ||
        fail "$image journal header differs from the manifest"
    remainder="$(od -An -j 68 -tx1 journal.dump | tr -d ' 0*\n')"
    [[ -z "$remainder" ]] || fail "$image journal has data after its header"
    rm -- journal.dump
}

verify_foreign_journal() {
    local image="$1" expected="$2" header bytes result=0
    header="$(dumpe2fs -h "$image")"
    if ! awk '
        /^Filesystem features:/ && /needs_recovery/ { dirty = 1 }
        /^Journal features:/ && /journal_checksum_v3/ { checksummed = 1 }
        END { exit !(dirty && checksummed) }
    ' <<<"$header"; then
        fail "$image does not have a pending checksum v3 transaction"
    fi

    cp --sparse=always -- "$image" journal-replay.img
    e2fsck -fy -E journal_only journal-replay.img >journal-replay.log 2>&1 || result=$?
    if ((result > 1)) || ! awk '/recovering journal/ { replay = 1 } END { exit !replay }' journal-replay.log; then
        cat journal-replay.log >&2
        fail "$image has no transaction that e2fsck can replay"
    fi

    debugfs_read 'dump /dirty replayed-file' journal-replay.img
    bytes="$(wc -c <"$expected")"
    cmp -n "$bytes" "$expected" replayed-file ||
        fail "$image replay did not restore the logged bytes"
    rm -- journal-replay.img journal-replay.log replayed-file
}

verify_windows() {
    local image="$1" list="$2" inode_row="$3" inode size rows offset expected actual
    read -r inode _ _ _ _ _ size _ <<<"$inode_row"
    local bs="${image%.img}"
    bs="${bs##*-}"
    rows="$(awk -v number="$inode" '$1 == "window" && $2 == number { print $3, $4 }' "$list")"
    [[ -n "$rows" ]] || fail "$list has no byte windows for inode $inode"

    local end logical skip take physical piece
    while read -r offset expected; do
        end=$((offset + 4096))
        if ((end > size)); then end="$size"; fi
        actual=""
        while ((offset < end)); do
            logical=$((offset / bs))
            skip=$((offset % bs))
            take=$((bs - skip))
            if ((take > end - offset)); then take=$((end - offset)); fi
            physical="$(debugfs_read "bmap <$inode> $logical" "$image")"
            if [[ "$physical" == 0 || "$physical" == *' (uninit)' ]]; then
                piece="$(dd if=/dev/zero bs=1 count="$take" 2>/dev/null | hex_bytes)"
            else
                [[ "$physical" =~ ^[0-9]+$ ]] || fail "invalid bmap output ($physical)"
                piece="$(
                    dd if="$image" bs="$bs" skip="$physical" count=1 2>/dev/null |
                        dd bs=1 skip="$skip" count="$take" 2>/dev/null | hex_bytes
                )"
            fi
            actual="$actual$piece"
            offset=$((offset + take))
        done
        [[ "${actual:--}" == "$expected" ]] ||
            fail "$image file $inode byte window ending at $offset differs from the manifest"
    done <<<"$rows"
}

check_space() {
    local used
    used="$(du -sk . | awk 'NR == 1 {print $1}')"
    ((used <= 256 * 1024)) || fail "image check directory exceeds 256 MiB"
}

verify_images() {
    require_e2fsprogs

    local size set_name image list header features rows row
    local expected="has_journal ext_attr filetype extent 64bit flex_bg sparse_super large_file huge_file dir_nlink extra_isize metadata_csum"
    for size in 1024 2048 4096; do
        for set_name in empty tree names attributes sparse groups; do
            image="$set_name-$size.img"
            list="$set_name-$size.list"
            check_space
            e2fsck -fn "$image"
            header="$(dumpe2fs -h "$image")"
            features="$(awk '/^Filesystem features:/ { $1 = $2 = ""; sub(/^ +/, ""); print }' <<<"$header")"
            [[ "$features" == "$expected" ]] || fail "$image has unexpected features ($features)"
            [[ "$(awk '/^Total journal blocks:/ { print $4 }' <<<"$header")" == 1024 ]] ||
                fail "$image does not have 1024 journal blocks"

            rows="$(awk '
                $1 == "inode" {
                    if (NF != 17 || seen[$2]++) invalid = 1
                    sub(/^inode /, "")
                    print
                }
                $1 == "dir" { referenced[$2] = 1; referenced[$3] = 1 }
                $1 ~ /^(data|link|window|extent|attribute)$/ { referenced[$2] = 1 }
                END {
                    for (inode in referenced)
                        if (!seen[inode]) invalid = 1
                    exit (invalid || !(seen[2] && seen[8] && seen[11]))
                }
            ' "$list")" || fail "$list is missing required inode metadata"
            while IFS= read -r row; do
                verify_inode "$image" "$list" "$row"
            done <<<"$rows"
            check_space

            if [[ "$size" == 4096 && "$set_name" == empty ]]; then
                # The final check damages only the checksum of a verified image.
                mv -- "$image" bad-checksum.img
            else
                rm -- "$image"
            fi
            rm -- "$list"
        done
    done

    dd if=/dev/zero of=bad-checksum.img bs=1 seek=2044 count=4 conv=notrunc 2>/dev/null
    if e2fsck -fn bad-checksum.img >bad-checksum.log 2>&1; then
        fail "e2fsck accepted an image with a damaged checksum"
    fi
    awk '/[Cc]hecksum does not match/ { found = 1 } END { exit !found }' bad-checksum.log ||
        fail "e2fsck failed without reporting the damaged checksum"
    rm -- bad-checksum.img bad-checksum.log debugfs.stderr
}

fixture_image=ubuntu@sha256:2cdbdced2e493da98397988c0b9d4da21e8d4e4294a9bda51ee17d2df95e246a

require_docker() {
    command -v docker >/dev/null || fail "install Docker to run e2fsprogs in Ubuntu"
    docker info --format '{{.ServerVersion}}' >/dev/null 2>&1 ||
        fail "start Docker to run e2fsprogs in the Ubuntu container"
}

make_fixtures() {
    local destination="$1" absolute work
    require_docker
    mkdir -- "$destination" || fail "choose a new fixture output directory"
    absolute="$(cd "$destination" && pwd)"
    mkdir -p "$repo_root/target"
    work="$(mktemp -d "$repo_root/target/ext4-make.XXXXXX")"
    trap 'rm -rf -- "$work"' EXIT
    docker run --rm --platform linux/amd64 --hostname axiom-ext4-fixtures \
        --user "$(id -u):$(id -g)" --workdir /work \
        --mount "type=bind,source=$work,target=/work" \
        --mount "type=bind,source=$absolute,target=/output" \
        --mount "type=bind,source=$repo_root/tools/ext4-images.sh,target=/check.sh,readonly" \
        --mount "type=bind,source=$repo_root/tools/mkext4/fixtures,target=/recipe,readonly" \
        "$fixture_image" bash /recipe/make.sh
    echo "$absolute"
    rm -rf -- "$work"
    trap - EXIT
}

# The tests write the disks, e2fsck repairs them, and the tests look at the
# files again.
check_crashes() {
    local host="$1" crash="$2" recipe="$repo_root/tools/mkext4/fixtures/crash.pl"
    mkdir -- "$crash"
    crash_test "$crash" disks_go_to_other_tools
    if [[ "$host" == Darwin ]]; then
        docker run --rm --init --platform linux/amd64 \
            --mount "type=bind,source=$crash,target=/crash" \
            --mount "type=bind,source=$recipe,target=/crash.pl,readonly" \
            --workdir /crash "$fixture_image" perl /crash.pl
    else
        (cd "$crash" && perl "$recipe")
    fi
    crash_test "$crash" other_tools_find_the_same_files
    rm -rf -- "$crash"
}

crash_test() {
    local crash="$1" name="$2" log="$1.log"
    AXIOM_EXT4_CRASH_DIR="$crash" cargo test --locked --quiet -p ext4 --lib -- \
        --exact "writer::tests::tools::$name" >"$log" 2>&1 || {
        cat "$log" >&2
        fail "the crash test $name failed"
    }
    # A renamed test would run nothing and pass.
    grep -q '^test result: ok. 1 passed' "$log" || fail "there is no crash test $name"
    rm -- "$log"
}

if [[ "${BASH_SOURCE[0]}" != "$0" ]]; then
    return
fi

repo_root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
if [[ "$#" == 2 && "$1" == make ]]; then
    make_fixtures "$2"
    exit 0
fi
if [[ "$#" != 1 || "$1" != check ]]; then
    echo "usage: $0 check | make <new-output-directory>" >&2
    exit 2
fi

cd "$repo_root"
(cd system/filesystem/ext4/tests/images && shasum -a 256 -c SHA256SUMS >/dev/null) ||
    fail "a committed ext4 volume or list differs from SHA256SUMS"

host="$(uname -s)"
case "$host" in
    Linux) require_e2fsprogs ;;
    Darwin) require_docker ;;
    *) fail "the image check supports Linux and macOS" ;;
esac

mkdir -p target
work="$(mktemp -d "$repo_root/target/ext4.XXXXXX")"
trap 'rm -rf -- "$work"' EXIT
check_crashes "$host" "$work/crash"
for size in 1024 2048 4096; do
    for set_name in empty tree names attributes sparse groups; do
        image="$work/$set_name-$size"
        cargo run --locked --quiet -p mkext4 -- "$set_name" "$size" "$image.img" >"$image.list"
    done
done

if [[ "$host" == Darwin ]]; then
    docker run --rm --platform linux/amd64 \
        --mount "type=bind,source=$work,target=/images" \
        --mount "type=bind,source=$repo_root/tools/ext4-images.sh,target=/check.sh,readonly" \
        --workdir /images "$fixture_image" bash -c 'source /check.sh; verify_images'
else
    cd "$work"
    verify_images
fi
