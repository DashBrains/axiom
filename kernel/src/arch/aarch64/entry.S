.section .text.entry, "ax"
.global _start
.type _start, %function
_start:
    msr daifset, #0xf
    msr spsel, #1

    adrp x1, __bss_start
    add x1, x1, :lo12:__bss_start
    adrp x2, __bss_end
    add x2, x2, :lo12:__bss_end
1:
    cmp x1, x2
    b.hs 2f
    stp xzr, xzr, [x1], #16
    b 1b
2:
    adrp x1, __stack_top
    add x1, x1, :lo12:__stack_top
    mov sp, x1

    adrp x1, vectors
    add x1, x1, :lo12:vectors
    msr vbar_el1, x1
    isb
    bl {boot}
    brk #0
.size _start, . - _start

// Each entry owns 128 bytes. Only a synchronous trap from EL1 with SP_EL1
// can return. All other slots report their number and end the guest.
.macro fatal_vector number
    .balign 128
    mov x0, #\number
    mrs x1, esr_el1
    mrs x2, elr_el1
    b {fatal}
.endm

.balign 2048
vectors:
    fatal_vector 0
    fatal_vector 1
    fatal_vector 2
    fatal_vector 3

    .balign 128
    b sync_el1
    fatal_vector 5
    fatal_vector 6
    fatal_vector 7

    fatal_vector 8
    fatal_vector 9
    fatal_vector 10
    fatal_vector 11

    fatal_vector 12
    fatal_vector 13
    fatal_vector 14
    fatal_vector 15
.balign 2048

sync_el1:
    // Preserve caller-saved registers, including LR. Rust preserves x19-x29.
    stp x0, x1, [sp, #-160]!
    stp x2, x3, [sp, #16]
    stp x4, x5, [sp, #32]
    stp x6, x7, [sp, #48]
    stp x8, x9, [sp, #64]
    stp x10, x11, [sp, #80]
    stp x12, x13, [sp, #96]
    stp x14, x15, [sp, #112]
    stp x16, x17, [sp, #128]
    stp x18, x30, [sp, #144]

    mrs x0, esr_el1
    mrs x1, elr_el1
    bl {sync}
    msr elr_el1, x0

    ldp x18, x30, [sp, #144]
    ldp x16, x17, [sp, #128]
    ldp x14, x15, [sp, #112]
    ldp x12, x13, [sp, #96]
    ldp x10, x11, [sp, #80]
    ldp x8, x9, [sp, #64]
    ldp x6, x7, [sp, #48]
    ldp x4, x5, [sp, #32]
    ldp x2, x3, [sp, #16]
    ldp x0, x1, [sp], #160
    eret
