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
#   5. no inline assembly or architecture-only symbols outside arch/;
#   6. freestanding packages use overridable Cargo target defaults.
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
        kernel) echo "src acpi-tables boot-handoff handle-table loader mapping-table object-arena message-queue cmos-rtc" ;;
        system) echo "supervisor process filesystem networking identity device-manager logging shell utilities linux" ;;
        drivers) echo "storage network usb display virtio" ;;
        runtime) echo "native libc posix" ;;
        sdk) echo "c rust cpp" ;;
        protocols) echo "kernel-abi filesystem device process network wire word-count" ;;
        tools) echo "boot-image mkinitramfs mkdatadisk mkext4 mkfatdisk netpeer package-manager debugger" ;;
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
# Check Rust tokens so grouped imports, renamed imports and direct references
# get the same check. Discard comments and literals except the target and
# feature names used in the exact crate-root conditions below.
# The scan covers `kernel/src/`. The separate UEFI application in
# `kernel/loader/` owns its firmware and machine operations. The kernel
# libraries deny unsafe code. A plain identifier with a listed name also fails.
kernel_sources=()
while IFS= read -r path; do
    case "$path" in
        kernel/src/arch/*) ;;
        kernel/src/*.rs) [[ ! -f "$path" ]] || kernel_sources+=("$path") ;;
    esac
done <<<"$files"

arch_symbols=""
if ((${#kernel_sources[@]})); then
    arch_symbols="$(LC_ALL=C awk '
        BEGIN {
            names = "asm global_asm naked_asm target_arch target_feature"
            names = names " x86_64 aarch64 pic pit gdt idt tss cmos cmos_rtc rdrand ring3 PciConfig"
            names = names " bootloader_api BootInfo BootloaderConfig BOOTLOADER_CONFIG entry_point"
            names = names " apic local_apic io_apic x2apic IA32_APIC_BASE"
            names = names " abi_x86_interrupt Faulted FaultKind FaultSite SyscallFrame"
            names = names " VirtAddr PhysAddr PageTableFlags level_4_entry_present kernel_half_matches"
            names = names " KernelHalfFrozen HugePage com1 com1_emergency COM1 RDRAND HPET_BASE"
            names = names " not_present_user_data LoadSs BadStack X87 InvalidOpcode InvalidTss"
            names = names " GeneralProtection StackSegment DeviceNotAvailable"
            names = names " rip rsp rsp0 RSP0 cr2 cr3 CR2 CR3 rflags rax rbx rcx rdx rsi rdi rbp"
            names = names " r8 r9 r10 r11 r12 r13 r14 r15 iretq int3 invlpg"
            size = split(names, symbols)
            for (i = 1; i <= size; i++) forbidden[symbols[i]] = 1
        }
        function refused(i) {
            if (token[i] in forbidden) return !allowed(i)

            # Another file could bring in code that this scan does not see.
            if (token[i] == "include") return token[i+1] == "!"
            if (token[i] == "path") return token[i-2] == "#" && token[i-1] == "["
            return 0
        }
        function matches(start, expected,    parts, size, j) {
            size = split(expected, parts, " ")
            for (j = 1; j <= size; j++)
                if (token[start+j-1] != parts[j]) return 0
            return 1
        }
        function allowed(i,    symbol) {
            symbol = token[i]

            # The bootloader macro, not a value of that name.
            if (symbol == "entry_point") return token[i+1] != "!"

            if (symbol == "apic" && path == "kernel/src/tests/mod.rs")
                return matches(i-1, "mod apic ;") || matches(i, "apic :: run ( ) ;")

            if (path == "kernel/src/main.rs") {
                # Only x86-64 needs the interrupt ABI feature.
                if (symbol == "abi_x86_interrupt")
                    return matches(i-11, "# ! [ cfg_attr ( target_arch = \"x86_64\" , feature ( abi_x86_interrupt ) ) ]")

                if (symbol == "target_arch") {
                    # The x86-64 IPC code uses fallible boxed allocation.
                    if (matches(i-5, "# ! [ cfg_attr ( target_arch = \"x86_64\" , feature ( allocator_ext ) ) ]"))
                        return 1

                    if (matches(i-5, "# ! [ cfg_attr ( target_arch = \"x86_64\" , feature ( abi_x86_interrupt ) ) ]"))
                        return 1

                    # The common boot modules and QEMU test fixtures need the
                    # architecture operations that ARM64 memory work will add.
                    if (matches(i-4, "# [ cfg ( target_arch = \"x86_64\" ) ]")) {
                        if (matches(i+5, "extern crate alloc ;")) return 1
                        if (token[i+5] == "mod" && token[i+7] == ";" &&
                            token[i+6] ~ /^(boot|console|devices|filesystem|ipc|memory|objects|process|scheduler|syscall)$/)
                            return 1
                        if (matches(i+5, "use console :: force_write_fmt ;")) return 1
                    }
                    if (matches(i-6, "# [ cfg ( all ( target_arch = \"x86_64\" , feature = \"qemu-test\" ) ) ] mod tests ;"))
                        return 1

                    # Single-case x86-64 images leave common code unused.
                    if (matches(i-7, "# ! [ cfg_attr ( all ( target_arch = \"x86_64\" , feature = \"qemu-test\" , not ( feature = \"lint-all-cases\" ) ) , expect ( dead_code , reason = ) ) ]"))
                        return 1

                    # The ARM64 panic path has only the emergency writer.
                    if (matches(i-4, "# [ cfg ( target_arch = \"aarch64\" ) ] use arch :: force_write_fmt ;"))
                        return 1
                }
            }

            # User-space device access replaces the kernel PCI transport.
            if (symbol == "PciConfig")
                return token[i+1] != "as" &&
                    (path == "kernel/src/devices/mod.rs" || path == "kernel/src/devices/virtio.rs")

            # The clock service takes over from this RTC sample.
            if (path == "kernel/src/devices/wall_clock.rs") {
                if (symbol == "cmos")
                    return token[i-2] == "arch" && token[i-1] == "::" &&
                        token[i+1] == "::" && token[i+2] == "read"
                if (symbol == "cmos_rtc")
                    return token[i+1] == "::" && token[i+2] ~ /^(Error|read_settled|decode)$/
            }

            # The fault interface and legacy ABI removal retire these wait assertions.
            if (symbol == "Faulted")
                return token[i-2] != "ExitStatus" ||
                    ((path == "kernel/src/tests/ipc.rs" || path == "kernel/src/tests/spawn.rs") &&
                    token[i+1] == "(" && token[i+2] == "14" && token[i+3] == ")")
            return 0
        }
        function check_file(    i) {
            for (i = 1; i <= count; i++)
                if (refused(i))
                    printf "%s:%d: %s\n", path, source_line[i], token[i]
            for (i in token) delete token[i]
            for (i in source_line) delete source_line[i]
            count = 0
        }
        FNR == 1 {
            check_file()
            path = FILENAME
            block = quoted = 0
            raw_end = ""
        }
        {
            rest = $0
            while (length(rest)) {
                if (block) {
                    if (!match(rest, /\/\*|\*\//)) break
                    block += (substr(rest, RSTART, 2) == "/*" ? 1 : -1)
                    rest = substr(rest, RSTART + 2)
                } else if (raw_end != "") {
                    closing = index(rest, raw_end)
                    if (!closing) break
                    rest = substr(rest, closing + length(raw_end))
                    raw_end = ""
                } else if (quoted) {
                    if (!match(rest, /^([^"\\]|\\.)*"/)) break
                    rest = substr(rest, RLENGTH + 1)
                    quoted = 0
                } else if (rest ~ /^\/\//) {
                    break
                } else if (rest ~ /^\/\*/) {
                    block = 1
                    rest = substr(rest, 3)
                } else if (match(rest, /^(b|c)?r#*"/)) {
                    raw_end = substr(rest, 1, RLENGTH)
                    gsub(/[^#]/, "", raw_end)
                    raw_end = "\"" raw_end
                    rest = substr(rest, RLENGTH + 1)
                } else if (token[count] == "=" &&
                            ((token[count-1] == "target_arch" && match(rest, /^"(x86_64|aarch64)"/)) ||
                             (token[count-1] == "feature" && match(rest, /^"(qemu-test|lint-all-cases)"/)))) {
                    token[++count] = substr(rest, 1, RLENGTH)
                    source_line[count] = FNR
                    rest = substr(rest, RLENGTH + 1)
                } else if (match(rest, /^(b|c)?"/)) {
                    quoted = 1
                    rest = substr(rest, RLENGTH + 1)
                } else if (match(rest, /^b?\047(\\u\{[[:xdigit:]_]+\}|\\x[[:xdigit:]][[:xdigit:]]|\\.|[\200-\377]+|[^\\\047])\047/)) {
                    rest = substr(rest, RLENGTH + 1)
                } else if (match(rest, /^\047[[:alpha:]_][[:alnum:]_]*/)) {
                    rest = substr(rest, RLENGTH + 1)
                } else if (match(rest, /^[[:space:]]+/)) {
                    rest = substr(rest, RLENGTH + 1)
                } else {
                    match(rest, /^(r#)?[[:alpha:]_][[:alnum:]_]*|^[0-9][[:alnum:]_]*|^::|^./)
                    word = substr(rest, 1, RLENGTH)
                    rest = substr(rest, RLENGTH + 1)
                    sub(/^r#/, "", word)
                    token[++count] = word
                    source_line[count] = FNR
                }
            }
        }
        END { check_file() }
    ' "${kernel_sources[@]}")"
fi
if [[ -n "$arch_symbols" ]]; then
    fail "architecture-specific symbols or included files outside kernel/src/arch/ (rule 8):"
    echo "$arch_symbols" >&2
fi

forced_targets="$(git grep --untracked -n -E "^[^#]*forced-target[\"']?[[:space:]]*=" -- '*Cargo.toml' || true)"
if [[ -n "$forced_targets" ]]; then
    fail "forced-target assignments are forbidden. Use default-target."
    echo "$forced_targets" >&2
fi

if ((failures > 0)); then
    echo "layout: $failures violation(s); see 'Source layout' in docs/ARCHITECTURE.md" >&2
    exit 1
fi
echo "layout: ok"
