#!/usr/bin/env bash
# Enforce "Source layout" in docs/ARCHITECTURE.md and rule 8 in
# docs/DEVELOPMENT.md (architecture-specific code stays under kernel/src/arch/).
#
# Checks every file Git tracks or would track (untracked files that are not
# ignored count too, so a misplaced new file fails before it is committed):
#   1. top-level entries are a known area or a known repository file;
#   2. each area's second level is one of its documented directories;
#   3. kernel/src holds only main.rs and subsystem directories, and
#      kernel/src/arch only known architectures;
#   4. every Cargo package is a workspace member, and every member exists
#      and declares a license;
#   5. no inline assembly or `x86_64` crate use in the kernel outside arch/.
#
# Usage: tools/check-layout.sh   (exit status 1 on any violation)
set -euo pipefail

repo_root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$repo_root"

failures=0
fail() {
    echo "layout: $*" >&2
    failures=$((failures + 1))
}

# Allowed second-level directories per area (space-separated). Keep in sync
# with "Source layout" in docs/ARCHITECTURE.md.
allowed_in() {
    case "$1" in
        kernel) echo "src handle-table object-arena message-queue cmos-rtc" ;;
        system) echo "supervisor process filesystem networking identity device-manager logging shell utilities linux" ;;
        drivers) echo "storage network usb display virtio" ;;
        runtime) echo "native libc posix" ;;
        sdk) echo "c rust cpp" ;;
        protocols) echo "kernel-abi filesystem device process network wire word-count" ;;
        tools) echo "boot-image mkinitramfs mkdatadisk mkfatdisk netpeer package-manager debugger" ;;
        tests) echo "kernel services compatibility integration" ;;
        *) echo "" ;;
    esac
}

contains() {
    local word=$1 list=$2 item
    for item in $list; do
        if [[ "$item" == "$word" ]]; then
            return 0
        fi
    done
    return 1
}

readonly top_files="AGENTS.md CLAUDE.md README.md CONTRIBUTING.md SECURITY.md LICENSE LICENSE-APACHE LICENSE-MIT Cargo.toml Cargo.lock rust-toolchain.toml deny.toml about.toml clippy.toml .gitignore .gitattributes atlas.json atlas.lock.json"
readonly top_dirs=".atlas .cargo .github docs kernel system drivers runtime sdk protocols tools tests"
readonly kernel_subsystems="arch boot memory scheduler objects capabilities ipc interrupts synchronization syscall process console filesystem devices tests"
readonly architectures="x86_64 aarch64"

files="$(git ls-files --cached --others --exclude-standard)"

while IFS= read -r path; do
    [[ -z "$path" ]] && continue
    # Skip files deleted from the work tree but still in the index.
    [[ -e "$path" ]] || continue
    top="${path%%/*}"
    if [[ "$path" != */* ]]; then
        contains "$top" "$top_files" || fail "unexpected top-level file: $path"
        continue
    fi
    contains "$top" "$top_dirs" || {
        fail "unexpected top-level directory: $top/ ($path)"
        continue
    }
    rest="${path#*/}"
    case "$top" in
        .atlas | .cargo | .github | docs) continue ;;
    esac
    if [[ "$rest" != */* ]]; then
        # A file directly in an area: kernel/Cargo.toml and tools/*.sh only.
        case "$top/$rest" in
            kernel/Cargo.toml) ;;
            tools/*.sh) ;;
            *) fail "unexpected file directly in $top/: $path" ;;
        esac
        continue
    fi
    second="${rest%%/*}"
    contains "$second" "$(allowed_in "$top")" ||
        fail "$top/$second/ is not a documented $top area ($path)"
    if [[ "$top/$second" == kernel/src ]]; then
        inner="${rest#src/}"
        if [[ "$inner" != */* ]]; then
            [[ "$inner" == main.rs ]] ||
                fail "kernel/src/$inner: subsystems are directories (kernel/src/<subsystem>/mod.rs)"
        else
            subsystem="${inner%%/*}"
            contains "$subsystem" "$kernel_subsystems" ||
                fail "kernel/src/$subsystem/ is not a documented kernel subsystem ($path)"
            if [[ "$subsystem" == arch && "$inner" == arch/*/* ]]; then
                arch_name="${inner#arch/}"
                arch_name="${arch_name%%/*}"
                contains "$arch_name" "$architectures" ||
                    fail "kernel/src/arch/$arch_name/ is not a supported architecture"
            fi
        fi
    fi
done <<<"$files"

# Every package is a workspace member and every member is a package.
members="$(sed -n '/^members = \[/,/^\]/p' Cargo.toml | grep -o '"[^"]*"' | tr -d '"')"
for member in $members; do
    if [[ ! -f "$member/Cargo.toml" ]]; then
        fail "workspace member $member has no Cargo.toml"
        continue
    fi
    grep -qE '^license(\.workspace)? = ' "$member/Cargo.toml" ||
        fail "$member/Cargo.toml declares no license"
done
while IFS= read -r manifest; do
    [[ -z "$manifest" || "$manifest" == Cargo.toml ]] && continue
    [[ -e "$manifest" ]] || continue
    contains "${manifest%/Cargo.toml}" "$members" ||
        fail "${manifest%/Cargo.toml} is a package but not a workspace member"
done <<<"$(grep -E '(^|/)Cargo.toml$' <<<"$files" || true)"

# Rule 8: architecture-specific code stays under kernel/src/arch/.
arch_leaks="$(git grep --untracked -n -E '(global_asm|naked_asm|asm)!|x86_64::' -- 'kernel/src' ':!kernel/src/arch' || true)"
if [[ -n "$arch_leaks" ]]; then
    fail "architecture-specific code outside kernel/src/arch/ (rule 8):"
    echo "$arch_leaks" >&2
fi

if ((failures > 0)); then
    echo "layout: $failures violation(s); see 'Source layout' in docs/ARCHITECTURE.md" >&2
    exit 1
fi
echo "layout: ok"
