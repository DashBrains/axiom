#!/usr/bin/env bash
# Check that a built x86-64 kernel leaves the vector registers to programs
# (invariant I7). It reads the disassembly, so it also covers code from
# dependencies and what the compiler generates.
#
# - No instruction names an x87, MMX, SSE, or AVX register or works on that
#   state, except the three of the thread switch.
# - `save_registers` starts with `fxsave64`, and `load_registers` starts with
#   `fninit` and `fxrstor64`. Nothing jumps past the start of the two.
# - No address is relative to `fs` or `gs`, whose bases belong to programs, and
#   no instruction but `wrmsr` works on the bases.
#
# Every run first checks short listings that it has to refuse.
#
# Usage: tools/check-vector-use.sh KERNEL...   (exit status 1 on any violation)
set -euo pipefail

if (($# == 0)); then
    echo "usage: $0 KERNEL..." >&2
    exit 2
fi

# check_listing NAME LEAST: reads a disassembly with at least LEAST
# instructions, and prints every violation.
#
# In a listing line, a tab comes before each prefix, before the instruction,
# and before its operands. Other lines name a function or a section.
check_listing() {
    LC_ALL=C awk -F '\t' -v name="$1" -v least="$2" '
        function report(message) {
            printf "%s: %s\n", name, message
            bad = 1
        }
        BEGIN {
            save = "6vector14save_registers"
            load = "6vector14load_registers"
            vector = "^(f.*|wait|emms|(v?ld|v?st)mxcsr|xsave.*|xrstor.*|xgetbv|xsetbv|vzero.*|(ld|st)tilecfg|tilerelease)$"
            base = "^(swapgs|(rd|wr)[fg]sbase[lq]?)$"
            # The disassembler does not print the segment of these.
            hidden = "^(xlatb|u?monitorx?|clzero|<unknown>)$"
        }
        /\tfile format / { next }
        /^[^ \t].*>:$/ { place = $0; position = 0; next }
        NF < 2 { next }
        {
            instructions++
            position++
            text = $0
            sub(/^[ \t]+/, "", text)

            if (position == 1 && place ~ save ">:$" && text == "fxsave64\t(%rdi)") { saves++; next }
            if (position == 1 && place ~ load ">:$" && text == "fninit") { starts++; next }
            if (position == 2 && place ~ load ">:$" && text == "fxrstor64\t(%rdi)") { loads++; next }

            # A prefix can stand before the instruction, so every word counts.
            # An operand never looks like one of these names.
            count = split(text, words, /[ \t]+/)
            for (i = 1; i <= count; i++) {
                if (words[i] ~ vector)
                    report("vector state is used in " place " " text)
                if (words[i] ~ base)
                    report("the base of fs or gs is used in " place " " text)
                if (words[i] ~ hidden)
                    report("the segment or the instruction is not shown in " place " " text)
            }
            if (text ~ /%([xyz]?mm[0-9]|st|k[0-7]|tmm)/)
                report("a vector register is used in " place " " text)
            if (text ~ /%[fg]s:/)
                report("an address is relative to fs or gs in " place " " text)
            if (text ~ save "\\+" || text ~ load "\\+")
                report("the save or the load is entered in the middle from " place " " text)
        }
        END {
            if (instructions < least)
                report("only " instructions + 0 " instructions found")
            if (saves != 1)
                report("fxsave64 starts save_registers " saves + 0 " times, not once")
            if (starts != 1 || loads != 1)
                report("fninit and fxrstor64 do not start load_registers exactly once")
            exit bad
        }
    '
}

# The lines are what `llvm-objdump` prints for such code.
self_test() {
    local save='<_R6vector14save_registers>:\n\tfxsave64\t(%rdi)\n\tretq\n'
    local load='<_R6vector14load_registers>:\n\tfninit\n\tfxrstor64\t(%rdi)\n\tretq\n'
    local good="$save$load<other>:\n\tlock\t\tincq\t(%rdi)\n\tretq\n"
    local refused=(
        "$good\tpxor\t%xmm1, %xmm0\n"
        "$good\twait\n"
        "$good\taddr32\t\tfnclex\n"
        "$good\taddr32\t\tvzeroupper\n"
        "$good\trep\t\taddr32\t\tfnclex\n"
        "$good\tfxsave64\t(%rdi)\n"
        "$good\tfninit\n"
        "$good\tldtilecfg\t(%rdi)\n"
        "$good\tsttilecfg\t(%rdi)\n"
        "$good\ttilerelease\n"
        "$good\tswapgs\n"
        "$good\trdfsbaseq\t%rax\n"
        "$good\twrfsbaseq\t%rax\n"
        "$good\trdgsbasel\t%eax\n"
        "$good\twrgsbaseq\t%rax\n"
        # Prefixes that the printer shows, and segments that it hides.
        "$good\tmovq\t%gs:0x0, %rax\n"
        "$good\trep\t\tmovsb\t%fs:(%rsi), %es:(%rdi)\n"
        "$good\txlatb\n"
        "$good\taddr32\t\txlatb\n"
        "$good\tmonitor\n"
        "$good\tumonitor\t%rax\n"
        "$good\tclzero\n"
        "$good\t<unknown>\n"
        # Ways into the load that miss `fninit`.
        "$good\tjmp\t0x12 <_R6vector14load_registers+0x2>\n"
        "$save${load/\\tfxrstor64/<entry>:\\n\\tfxrstor64}"
        "$save<entry>:\n\tfninit\n${load/\\tfninit\\n/}"
        "$save${load/\\tfxrstor64/\\tnop\\n\\tfxrstor64}"
        "$save${load/\\tfninit/\\tnop\\n\\tfninit}"
        "$save${load/\\tfninit\\n/}"
        # The 32-bit forms, and no save.
        "${good/fxsave64/fxsave}"
        "${good/fxrstor64/fxrstor}"
        "$load"
        ''
    )

    if ! printf '%b' "$good" | check_listing 'good listing' 1; then
        echo "check-vector-use.sh: the self-test refuses a good listing" >&2
        return 1
    fi
    local listing
    for listing in "${refused[@]}"; do
        if printf '%b' "$listing" | check_listing 'bad listing' 1 >/dev/null; then
            printf 'check-vector-use.sh: the self-test accepts this listing:\n%b' "$listing" >&2
            return 1
        fi
    done
}

self_test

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
    check_listing "$kernel" 1000 <"$listing" >&2 || failed=1
done

if ((failed)); then
    exit 1
fi
echo "vector use: ok"
