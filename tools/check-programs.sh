#!/usr/bin/env bash
# Check built x86-64 programs before they ship.
#
# - No instruction is one of AES, carry-less multiplication, or SHA. Crypto
#   crates choose these at run time, so an update of one could bring them in
#   unseen (ADR 0029).
# - No instruction needs AVX or its state, which ring 3 cannot use (invariant
#   I7), and the disassembler knows every one.
# - No file names a path of this machine: the checkout, the cargo home, or the
#   toolchain. Such a path makes the boot archive differ between hosts
#   (ADR 0014).
#
# The script reads the disassembly, so it also covers code from dependencies.
# Every run first checks short listings that it has to refuse.
#
# Usage: tools/check-programs.sh PROGRAM...   (exit status 1 on any violation)
set -euo pipefail

if (($# == 0)); then
    echo "usage: $0 PROGRAM..." >&2
    exit 2
fi

repo_root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"

# check_listing NAME LEAST: reads a disassembly with at least LEAST
# instructions, and prints every violation. In a listing line, a tab comes
# before each prefix, before the instruction, and before its operands.
check_listing() {
    LC_ALL=C awk -F '\t' -v name="$1" -v least="$2" '
        function report(message) {
            printf "%s: %s\n", name, message
            bad = 1
        }
        BEGIN {
            crypto = "^v?(aes.*|pclmul.*|sha(1|256|512).*|gf2p8.*|encodekey.*|loadiwkey)$"
            # Every other instruction that starts with v needs AVX, or is for
            # virtual machines, which a program cannot use.
            other = "^(verr|verw)$"
            # These fault while the kernel keeps AVX off.
            extended = "^(xgetbv|xsetbv|xsave.*|xrstor.*)$"
        }
        /\tfile format / { next }
        /^[^ \t].*>:$/ { place = $0; next }
        NF < 2 { next }
        {
            instructions++
            text = $0
            sub(/^[ \t]+/, "", text)

            # A prefix can stand before the instruction, so every word counts.
            # An operand never looks like one of these names.
            count = split(text, words, /[ \t]+/)
            for (i = 1; i <= count; i++) {
                if (words[i] ~ crypto)
                    report("a crypto instruction is in " place " " text)
                else if (words[i] ~ /^v[a-z]/ && words[i] !~ other)
                    report("an AVX instruction is in " place " " text)
                else if (words[i] ~ extended)
                    report("an instruction for extended state is in " place " " text)
                else if (words[i] == "<unknown>")
                    report("an unknown instruction is in " place)
            }
            if (text ~ /%([yz]mm[0-9]|k[0-7]|tmm)/)
                report("an AVX register is in " place " " text)
        }
        END {
            if (instructions < least)
                report("only " instructions + 0 " instructions found")
            exit bad
        }
    '
}

# The lines are what `llvm-objdump` prints for such code.
self_test() {
    local good='<_start>:\n\tmovaps\t%xmm1, %xmm0\n\tverr\t%ax\n\tlock\t\tincq\t(%rdi)\n\tretq\n'
    local refused=(
        "$good\taesenc\t%xmm1, %xmm0\n"
        "$good\taesni256\t%xmm1, %xmm0\n"
        "$good\taeskeygenassist\t\$0x1, %xmm1, %xmm0\n"
        "$good\tvaesenclast\t%xmm2, %xmm1, %xmm0\n"
        "$good\tpclmulqdq\t\$0x0, %xmm1, %xmm0\n"
        "$good\tpclmullqlqdq\t%xmm1, %xmm0\n"
        "$good\tvpclmulqdq\t\$0x0, %xmm2, %xmm1, %xmm0\n"
        "$good\tsha256rnds2\t%xmm0, %xmm2, %xmm1\n"
        "$good\taddr32\t\tsha1msg1\t(%eax), %xmm1\n"
        "$good\tvaddps\t%xmm2, %xmm1, %xmm0\n"
        "$good\tvmovups\t(%rdi), %xmm0\n"
        "$good\tvzeroupper\n"
        "$good\txgetbv\n"
        "$good\txsave64\t(%rdi)\n"
        "$good\t<unknown>\n"
        "$good\tkmovq\t%rax, %k1\n"
        ''
    )

    if ! printf '%b' "$good" | check_listing 'good listing' 1; then
        echo "check-programs.sh: the self-test refuses a good listing" >&2
        return 1
    fi
    local listing
    for listing in "${refused[@]}"; do
        if printf '%b' "$listing" | check_listing 'bad listing' 1 >/dev/null; then
            printf 'check-programs.sh: the self-test accepts this listing:\n%b' "$listing" >&2
            return 1
        fi
    done
}

self_test

# The disassembler comes with the pinned toolchain (rust-toolchain.toml).
sysroot="$(rustc --print sysroot)"
objdump="$sysroot/lib/rustlib/$(rustc --print host-tuple)/bin/llvm-objdump"
if [[ ! -x "$objdump" ]]; then
    echo "check-programs.sh: llvm-objdump is not installed (rustup component add llvm-tools-preview)" >&2
    exit 1
fi

# Without a slash at the end, and absolute, as Cargo passes it on.
cargo_home="${CARGO_HOME:-$HOME/.cargo}"
if [[ -d "$cargo_home" ]]; then
    cargo_home="$(cd "$cargo_home" && pwd)"
fi

listing="$(mktemp "${TMPDIR:-/tmp}/axiom-disassembly.XXXXXX")"
trap 'rm -f "$listing"' EXIT

failed=0
for program in "$@"; do
    if [[ ! -f "$program" ]]; then
        echo "check-programs.sh: no program at $program" >&2
        failed=1
        continue
    fi

    "$objdump" --disassemble --no-show-raw-insn --no-leading-addr "$program" >"$listing"
    check_listing "$program" 100 <"$listing" >&2 || failed=1

    for path in "$repo_root" "$cargo_home" "$sysroot"; do
        # The path that the image build puts in place of every cargo home.
        [[ "$path" == /cargo ]] && continue
        if LC_ALL=C grep -aqF -- "$path/" "$program"; then
            echo "$program: names the path $path of this machine" >&2
            failed=1
        fi
    done
done

if ((failed)); then
    exit 1
fi
echo "programs: ok"
