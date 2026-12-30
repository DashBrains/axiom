#!/usr/bin/env bash
# Check that a built x86-64 kernel leaves the vector registers to programs
# (invariant I7). It reads the disassembly, so it also covers code from
# dependencies and what the compiler generates.
#
# - No instruction names an x87, MMX, SSE, or AVX register or works on that
#   state, except the three of the thread switch.
# - `fxsave64`, `fninit`, and `fxrstor64` occur once each, and `fninit`
#   directly before `fxrstor64`.
# - No address is relative to `fs` or `gs`, whose bases belong to programs.
#
# Usage: tools/check-vector-use.sh KERNEL...   (exit status 1 on any violation)
set -euo pipefail

if (($# == 0)); then
    echo "usage: $0 KERNEL..." >&2
    exit 2
fi

# The disassembler comes with the pinned toolchain (rust-toolchain.toml).
objdump="$(rustc --print sysroot)/lib/rustlib/$(rustc --print host-tuple)/bin/llvm-objdump"
if [[ ! -x "$objdump" ]]; then
    echo "check-vector-use.sh: llvm-objdump is not installed (rustup component add llvm-tools-preview)" >&2
    exit 1
fi

listing="$(mktemp "${TMPDIR:-/tmp}/axiom-disassembly.XXXXXX")"
trap 'rm -f "$listing"' EXIT

failed=0
for kernel in "$@"; do
    if [[ ! -f "$kernel" ]]; then
        echo "check-vector-use.sh: no kernel at $kernel" >&2
        failed=1
        continue
    fi
    "$objdump" --disassemble --no-show-raw-insn --no-leading-addr "$kernel" >"$listing"

    # In a listing line, a tab comes before the instruction and another one
    # before its operands. Other lines name a function or a section.
    LC_ALL=C awk -F '\t' -v kernel="$kernel" '
        function report(message) {
            printf "%s: %s\n", kernel, message
            bad = 1
        }
        /^[^ \t].*>:$/ { place = $0; next }
        # The heading of the file comes before the first function.
        NF < 2 || place == "" { next }
        {
            instructions++
            split($2, words, " ")
            name = words[1]
            # A prefix stands before the instruction it belongs to.
            if (name ~ /^(lock|rep|repe|repne|repz|repnz|data16|notrack)$/ && words[2] != "")
                name = words[2]

            if (name == "fxsave64" || name == "fninit" || name == "fxrstor64") {
                count[name]++
                if (name == "fxrstor64" && previous != "fninit")
                    report("fninit is not directly before fxrstor64 in " place)
            } else if ($0 ~ /%([xyz]?mm[0-9]|st|k[0-7]|tmm)/ ||
                name ~ /^(f.*|wait|emms|(v?ld|v?st)mxcsr|xsave.*|xrstor.*|xgetbv|xsetbv|vzero.*)$/) {
                report("vector state is used in " place " " $0)
            }
            if ($0 ~ /%[fg]s:/)
                report("an address is relative to fs or gs in " place " " $0)
            previous = name
        }
        END {
            if (instructions < 1000)
                report("only " instructions + 0 " instructions found")
            split("fxsave64 fninit fxrstor64", wanted, " ")
            for (i = 1; i <= 3; i++)
                if (count[wanted[i]] != 1)
                    report(wanted[i] " occurs " count[wanted[i]] + 0 " times, not once")
            exit bad
        }
    ' "$listing" >&2 || failed=1
done

if ((failed)); then
    exit 1
fi
echo "vector use: ok"
