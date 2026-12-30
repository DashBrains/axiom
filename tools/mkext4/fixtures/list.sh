# shellcheck shell=bash
# Read expected contents with e2fsprogs. This uses the shared debugfs helper
# and directory dump parser from the image cross-check.

list_fixture() {
    local image="$1" current=0 number children child kind report
    local queue=(2) seen='/2/'
    echo 'mount clean'
    while ((current < ${#queue[@]})); do
        number="${queue[current]}"
        current=$((current + 1))
        report="$(list_inode "$image" "$number")"
        printf '%s\n' "$report"
        read -r _ _ kind _ <<<"$report"
        if [[ "$kind" == directory ]]; then
            debugfs_read "dump <$number> directory.dump" "$image"
            children="$(directory_records "$number")"
            printf '%s\n' "$children"
            rm -- directory.dump
            while read -r _ _ child _; do
                [[ -n "$child" ]] || fail "$image emitted an empty directory list"
                if [[ "$seen" != *"/$child/"* ]]; then
                    seen="$seen$child/"
                    queue+=("$child")
                fi
            done <<<"$children"
        fi
    done
}

list_inode() {
    local image="$1" number="$2" stat fields output name
    stat="$(debugfs_read "stat <$number>" "$image")"
    fields="$(awk -v inode="$number" '
        $1 == "Inode:" && $2 == inode { kind = $4; mode = $(NF-2); flags = $NF }
        $1 == "Generation:" { gen = $2 }
        $1 == "User:" {
            uid = $2; gid = $4
            for (i = 5; i < NF; i++) if ($i == "Size:") size = $(i+1)
        }
        $1 == "Links:" { links = $2 }
        $1 ~ /^(a|c|m|cr)time:$/ { times[$1] = substr($2, 3) }
        /Device major\/minor number:/ { split($(NF-2), device, ":") }
        END {
            if (kind == "" || mode == "" || flags == "" || gen == "" || size == "" || links == "") exit 1
            print kind, mode, gen, uid, gid, size, links, flags,
                  device[1]+0, device[2]+0, times["atime:"], times["ctime:"],
                  times["mtime:"], (times["crtime:"] == "" ? "-" : times["crtime:"])
        }
    ' <<<"$stat")" || fail "unreadable stat for $image inode $number"$'\n'"$stat"
    printf 'inode %s %s\n' "$number" "$fields"
    local kind flags target
    read -r kind _ _ _ _ _ _ flags _ <<<"$fields"

    if [[ "$kind" == regular ]] && ((flags & 0x100000)); then
        printf 'unsupported %s verity\n' "$number"
        return
    elif [[ "$kind" == regular ]] && ((! (flags & 0x80000))); then
        printf 'unsupported %s block-map\n' "$number"
    elif [[ "$kind" == regular || "$kind" == symlink ]]; then
        if [[ "$kind" == symlink ]] && ((! (flags & 0x80000))); then
            output="$(awk -F '"' '/^Fast link dest:/ { print $2; found = 1 } END { exit !found }' <<<"$stat")"
            target="$(printf '%s' "$output" | hex_bytes)"
            printf 'link %s %s\n' "$number" "$target"
        else
            debugfs_read "dump <$number> content.dump" "$image"
            if [[ "$kind" == symlink ]]; then
                target="$(hex_bytes <content.dump)"
                printf 'link %s %s\n' "$number" "$target"
            else
                od -Ad -v -tx1 content.dump | awk -v n="$number" '
                    NF > 1 {
                        at = $1 + 0
                        $1 = ""; gsub(/ /, "")
                        if ($0 ~ /[^0]/) print "data", n, at, $0
                    }
                '
            fi
            rm -- content.dump
        fi
    fi

    output="$(debugfs_read "ea_list <$number>" "$image")"
    output="$(awk '/^  [^ ]+ \(/ { print $1 }' <<<"$output")"
    if [[ -n "$output" ]]; then
        while IFS= read -r name; do
            debugfs_read "ea_get -r -f attribute.dump <$number> $name" "$image"
            local value
            value="$(hex_bytes <attribute.dump)"
            printf 'attribute %s %s %s\n' "$number" "$name" "${value:--}"
            rm -- attribute.dump
        done <<<"$output"
    fi
}
