//! Position-independent test programs embedded in test kernels. Each entry
//! is an assembly symbol. Real programs are loaded from the boot archive.

use abi::AxiomError;
use abi::arch::x86_64::THREAD_SET_POINTER;
use abi::channel::{MAX_BYTES, QUEUE_MESSAGES};
use abi::syscall::{CLOSE, DUPLICATE, EXIT, READ, SLEEP, THREAD_EXIT, WAIT_ANY, WRITE, YIELD};

/// IF, which a program cannot change, and what `steady` sets: AC, NT, and DF.
const STEADY_FLAGS: u32 = 1 << 18 | 1 << 14 | 1 << 10 | 0x202;
/// The same with TF.
const ALL_FLAGS: u32 = STEADY_FLAGS | 1 << 8;

core::arch::global_asm!(
    ".pushsection .rodata.axiom_user_code, \"a\"",
    ".balign 16",
    ".global axiom_user_start",
    "axiom_user_start:",
    "axiom_user_hello_msg:",
    ".ascii \"hello from ring 3\\n\"",
    "axiom_user_hello_msg_end:",
    "axiom_user_got:",
    ".ascii \"got: \"",
    ".balign 16",
    // hello(console): write the message, exit(7), or exit(100 + status).
    ".global axiom_user_hello",
    "axiom_user_hello:",
    "lea rsi, [rip + axiom_user_hello_msg]",
    "lea rdx, [rip + axiom_user_hello_msg_end]",
    "sub rdx, rsi",
    "mov eax, {write}",
    "int 0x80",
    "test rax, rax",
    "jnz 2f",
    "mov edi, 7",
    "jmp 3f",
    "2:",
    "lea rdi, [rax + 100]",
    "3:",
    "mov eax, {exit}",
    "int 0x80",
    "ud2",
    // probe(number, a0, a1, a2): make one syscall, exit(status).
    ".global axiom_user_probe",
    "axiom_user_probe:",
    "mov rax, rdi",
    "mov rdi, rsi",
    "mov rsi, rdx",
    "mov rdx, rcx",
    "int 0x80",
    "mov rdi, rax",
    "mov eax, {exit}",
    "int 0x80",
    "ud2",
    // spin(iterations >= 1): busy loop in ring 3, then exit(0).
    ".global axiom_user_spin",
    "axiom_user_spin:",
    "4:",
    "dec rdi",
    "jnz 4b",
    "xor edi, edi",
    "mov eax, {exit}",
    "int 0x80",
    "ud2",
    ".if {smp_stress}",
    // smp_barrier(record, result): publish the CPU's TSS selector, arrive,
    // and wait for all four threads before returning the seeded result.
    ".global axiom_user_smp_barrier",
    "axiom_user_smp_barrier:",
    "xor eax, eax",
    "str ax",
    "mov [rdi], rax",
    "and rdi, -4096",
    "lock inc qword ptr [rdi]",
    ".Lsmp_barrier:",
    "pause",
    "cmp qword ptr [rdi], 4",
    "jne .Lsmp_barrier",
    "mov rdi, rsi",
    "mov eax, {thread_exit}",
    "int 0x80",
    "ud2",
    ".endif",
    ".if {smp_fixture}",
    // smp_hold(page, sleep_ticks, cookie): publish the TSS selector and keep
    // vector and TLS state while waiting for the kernel to set word 0.
    ".global axiom_user_smp_hold",
    "axiom_user_smp_hold:",
    "mov rbx, rdi",
    "mov r13, rsi",
    "mov r14, rdx",
    "mov [rbx + 32], r14",
    "mov rdi, r14",
    "shl rdi, 6",
    "add rdi, rbx",
    "mov [rdi + 32], r14",
    "mov eax, {set_pointer}",
    "int 0x80",
    "test rax, rax",
    "jnz .Lsmp_bad",
    "movq xmm0, r14",
    "fild dword ptr [rbx + 32]",
    "ldmxcsr [rbx + 24]",
    ".Lsmp_loop:",
    "movq rax, xmm0",
    "cmp rax, r14",
    "jne .Lsmp_bad",
    "cmp fs:[32], r14",
    "jne .Lsmp_bad",
    "fist dword ptr [rbx + 40]",
    "cmp [rbx + 40], r14d",
    "jne .Lsmp_bad",
    "stmxcsr [rbx + 40]",
    "mov eax, [rbx + 24]",
    "cmp [rbx + 40], eax",
    "jne .Lsmp_bad",
    "xor eax, eax",
    "str ax",
    "mov [rbx + 8], rax",
    "inc qword ptr [rbx + 16]",
    "cmp qword ptr [rbx], 0",
    "jne .Lsmp_end",
    "test r13, r13",
    "jz .Lsmp_loop",
    "mov rdi, r13",
    "mov eax, {sleep}",
    "int 0x80",
    "test rax, rax",
    "jz .Lsmp_loop",
    ".Lsmp_bad:",
    "mov edi, 99",
    "jmp .Lsmp_exit",
    ".Lsmp_end:",
    "xor edi, edi",
    ".Lsmp_exit:",
    "mov eax, {exit}",
    "int 0x80",
    "ud2",
    ".endif",
    ".if {smp_unmap_fixture}",
    ".global axiom_user_load_and_wait",
    "axiom_user_load_and_wait:",
    "mov rax, [rdi]",
    "mov [rsi], rax",
    ".Lload_wait:",
    "pause",
    "jmp .Lload_wait",
    ".endif",
    ".if {delegate_smp_fixture}",
    // delegate_counter(shared, index): increment shared[0] and shared[2 + index]
    // in ring 3; thread 0 checks shared[1] for exit(7) or ud2.
    ".global axiom_user_delegate_counter",
    "axiom_user_delegate_counter:",
    "lea rcx, [rdi + rsi*8 + 16]",
    ".Ldelegate_count_loop:",
    "lock inc qword ptr [rdi]",
    "inc qword ptr [rcx]",
    "test rsi, rsi",
    "jnz .Ldelegate_count_loop",
    "mov rax, [rdi + 8]",
    "test rax, rax",
    "jz .Ldelegate_count_loop",
    "cmp rax, 1",
    "jne .Ldelegate_count_fault",
    "mov edi, 7",
    "mov eax, {exit}",
    "int 0x80",
    ".Ldelegate_count_fault:",
    "ud2",
    // delegate_touch(status): read status[0], write 44 to status[1] and read it
    // back, read status[2], store the sum at status[4], set status[3] = 1, then
    // spin until status[5] != 0. Command 1 exits(0); command 2 writes status[1].
    ".global axiom_user_delegate_touch",
    "axiom_user_delegate_touch:",
    "mov rcx, [rdi]",
    "mov rax, [rcx]",
    "mov rcx, [rdi + 8]",
    "mov qword ptr [rcx], 44",
    "add rax, [rcx]",
    "mov rcx, [rdi + 16]",
    "add rax, [rcx]",
    "mov [rdi + 32], rax",
    "mov qword ptr [rdi + 24], 1",
    ".Ldelegate_touch_spin:",
    "pause",
    "mov rax, [rdi + 40]",
    "test rax, rax",
    "jz .Ldelegate_touch_spin",
    "cmp rax, 2",
    "jne .Ldelegate_touch_exit",
    "mov rcx, [rdi + 8]",
    "mov qword ptr [rcx], 99",
    "mov edi, 99",
    "jmp .Ldelegate_touch_do_exit",
    ".Ldelegate_touch_exit:",
    "xor edi, edi",
    ".Ldelegate_touch_do_exit:",
    "mov eax, {exit}",
    "int 0x80",
    "ud2",
    ".endif",
    ".global axiom_user_invalid_opcode",
    "axiom_user_invalid_opcode:",
    "ud2",
    ".global axiom_user_privileged",
    "axiom_user_privileged:",
    "hlt",
    "ud2",
    ".global axiom_user_divide_by_zero",
    "axiom_user_divide_by_zero:",
    "xor ecx, ecx",
    "xor edx, edx",
    "mov eax, 1",
    "div ecx",
    "ud2",
    ".global axiom_user_bad_stack",
    "axiom_user_bad_stack:",
    "movabs rsp, 0x8000000000000000",
    "push rax",
    "ud2",
    // load_ss(selector): loads SS from `di`.
    ".global axiom_user_load_ss",
    "axiom_user_load_ss:",
    "mov ss, di",
    "ud2",
    // load(address) / store(address) / jump(address), then exit(0xdead)
    // if no fault happened.
    ".global axiom_user_load",
    "axiom_user_load:",
    "mov rax, qword ptr [rdi]",
    "jmp 5f",
    ".global axiom_user_store",
    "axiom_user_store:",
    "mov qword ptr [rdi], rax",
    "jmp 5f",
    ".global axiom_user_jump",
    "axiom_user_jump:",
    "jmp rdi",
    "5:",
    "mov edi, 0xdead",
    "mov eax, {exit}",
    "int 0x80",
    "ud2",
    // dup_write(console, rights): duplicate(console, rights), then write
    // the hello message through the copy; exit(write status), or
    // exit(100 + duplicate status) if duplicate failed.
    ".global axiom_user_dup_write",
    "axiom_user_dup_write:",
    "mov eax, {duplicate}",
    "int 0x80",
    "test rax, rax",
    "jnz 6f",
    "mov rdi, rdx",
    "lea rsi, [rip + axiom_user_hello_msg]",
    "lea rdx, [rip + axiom_user_hello_msg_end]",
    "sub rdx, rsi",
    "mov eax, {write}",
    "int 0x80",
    "mov rdi, rax",
    "jmp 7f",
    "6:",
    "lea rdi, [rax + 100]",
    "7:",
    "mov eax, {exit}",
    "int 0x80",
    "ud2",
    // close_twice(handle): close it twice, then write through it; exit
    // with the three statuses packed as first | second << 8 | write << 16.
    ".global axiom_user_close_twice",
    "axiom_user_close_twice:",
    "mov rbx, rdi",
    "mov eax, {close}",
    "int 0x80",
    "mov r12, rax",
    "mov rdi, rbx",
    "mov eax, {close}",
    "int 0x80",
    "mov r13, rax",
    "mov rdi, rbx",
    "lea rsi, [rip + axiom_user_hello_msg]",
    "mov edx, 5",
    "mov eax, {write}",
    "int 0x80",
    "mov r14, rax",
    "mov rdi, r12",
    "shl r13, 8",
    "or rdi, r13",
    "shl r14, 16",
    "or rdi, r14",
    "mov eax, {exit}",
    "int 0x80",
    "ud2",
    // reader(console): read until a newline (or 64 bytes), then write
    // "got: " and the bytes back; exit(byte count), or exit(100 + status).
    ".global axiom_user_reader",
    "axiom_user_reader:",
    "mov rbx, rdi",
    "sub rsp, 64",
    "xor r12d, r12d",
    "8:",
    "mov rdi, rbx",
    "lea rsi, [rsp + r12]",
    "mov edx, 64",
    "sub rdx, r12",
    "mov eax, {read}",
    "int 0x80",
    "test rax, rax",
    "jnz 9f",
    "add r12, rdx",
    "cmp r12, 64",
    "jae 10f",
    "cmp byte ptr [rsp + r12 - 1], 10",
    "jne 8b",
    "10:",
    "mov rdi, rbx",
    "lea rsi, [rip + axiom_user_got]",
    "mov edx, 5",
    "mov eax, {write}",
    "int 0x80",
    "mov rdi, rbx",
    "mov rsi, rsp",
    "mov rdx, r12",
    "mov eax, {write}",
    "int 0x80",
    "mov rdi, r12",
    "jmp 11f",
    "9:",
    "lea rdi, [rax + 100]",
    "11:",
    "mov eax, {exit}",
    "int 0x80",
    "ud2",
    // sleeper(ticks): sleep, then exit(sleep status).
    ".global axiom_user_sleeper",
    "axiom_user_sleeper:",
    "mov eax, {sleep}",
    "int 0x80",
    "mov rdi, rax",
    "mov eax, {exit}",
    "int 0x80",
    "ud2",
    // One SSE2 and one x87 calculation, then exit(3 + 4) and exit(1 + 1).
    ".global axiom_user_simd",
    "axiom_user_simd:",
    "mov eax, 3",
    "mov ecx, 4",
    "movd xmm0, eax",
    "movd xmm1, ecx",
    "paddd xmm0, xmm1",
    "movd edi, xmm0",
    "mov eax, {exit}",
    "int 0x80",
    "ud2",
    ".global axiom_user_x87",
    "axiom_user_x87:",
    "fld1",
    "fadd st(0), st(0)",
    "fistp dword ptr [rsp - 8]",
    "mov edi, dword ptr [rsp - 8]",
    "mov eax, {exit}",
    "int 0x80",
    "ud2",
    // Instructions that stay off for ring 3, then exit(0) if one runs.
    ".global axiom_user_avx",
    "axiom_user_avx:",
    "vxorps xmm0, xmm0, xmm0",
    "jmp .Lnot_refused",
    ".global axiom_user_xgetbv",
    "axiom_user_xgetbv:",
    "xor ecx, ecx",
    "xgetbv",
    "jmp .Lnot_refused",
    ".global axiom_user_read_base",
    "axiom_user_read_base:",
    "rdfsbase rax",
    ".Lnot_refused:",
    "xor edi, edi",
    "mov eax, {exit}",
    "int 0x80",
    "ud2",
    ".if {vector_fixture}",
    // The programs below share a page with the kernel. Word 0 asks a program
    // to end, and word 1 counts what it has done. At 512 and 2048 are wanted
    // registers in the layout of `fxsave64`, and at 1024 is a mask of the bits
    // to compare. The program saves its own at 1536.
    //
    // keep(page): loads the registers at 512 and compares them until word 0 is
    // set, then exit(0), or exit(100 + word) for the first word that differs.
    ".global axiom_user_keep",
    "axiom_user_keep:",
    "mov rbx, rdi",
    "lea r12, [rbx + 512]",
    "call .Lload_registers",
    ".Lkeep:",
    "call .Lcompare",
    "inc qword ptr [rbx + 8]",
    "cmp qword ptr [rbx], 0",
    "je .Lkeep",
    ".Lvector_end:",
    "xor edi, edi",
    "mov eax, {exit}",
    "int 0x80",
    "ud2",
    // calls(page): loads registers, makes the call in word 2 with the argument
    // in word 3, compares, and repeats that until word 0 is set. It takes the
    // registers at 512 and at 2048 in turn, so that an area saved before the
    // last load is wrong. Then exit(0), or exit(99) if the call failed.
    ".global axiom_user_calls",
    "axiom_user_calls:",
    "mov rbx, rdi",
    "lea r12, [rbx + 512]",
    ".Lcalls:",
    "call .Lload_registers",
    "mov rax, [rbx + 16]",
    "mov rdi, [rbx + 24]",
    "int 0x80",
    "mov edi, 99",
    "test rax, rax",
    "jnz .Lvector_exit",
    "call .Lcompare",
    "neg r12",
    "lea r12, [r12 + 2 * rbx + 512 + 2048]",
    "inc qword ptr [rbx + 8]",
    "cmp qword ptr [rbx], 0",
    "je .Lcalls",
    "jmp .Lvector_end",
    // initial(page): compares the registers it starts with, once.
    ".global axiom_user_initial",
    "axiom_user_initial:",
    "mov rbx, rdi",
    "lea r12, [rbx + 512]",
    "call .Lcompare",
    "jmp .Lvector_end",
    // Loads the registers at r12.
    ".Lload_registers:",
    "fninit",
    "fldcw word ptr [r12]",
    "ldmxcsr dword ptr [r12 + 24]",
    ".irp register, 7, 6, 5, 4, 3, 2, 1, 0",
    "fld tbyte ptr [r12 + 32 + 16 * \\register]",
    ".endr",
    ".irp register, 0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15",
    "movaps xmm\\register, xmmword ptr [r12 + 160 + 16 * \\register]",
    ".endr",
    "ret",
    // Compares the registers with those at r12.
    ".Lcompare:",
    "fxsave64 [rbx + 1536]",
    "xor ecx, ecx",
    ".Lcompare_word:",
    "mov rax, [rbx + 8 * rcx + 1536]",
    "xor rax, [r12 + 8 * rcx]",
    "and rax, [rbx + 8 * rcx + 1024]",
    "jnz .Ldiffers",
    "inc ecx",
    "cmp ecx, 64",
    "jne .Lcompare_word",
    "ret",
    ".Ldiffers:",
    "lea edi, [rcx + 100]",
    ".Lvector_exit:",
    "mov eax, {exit}",
    "int 0x80",
    "ud2",
    // pending(page): divides by zero with that error unmasked, and runs no
    // instruction that reports it until word 0 is set. Then exit(1) if the
    // error is gone.
    ".global axiom_user_pending",
    "axiom_user_pending:",
    "mov rbx, rdi",
    "fldcw word ptr [rbx + 512]",
    "fld1",
    "fldz",
    "fdivp st(1), st(0)",
    ".Lpending:",
    "inc qword ptr [rbx + 8]",
    "cmp qword ptr [rbx], 0",
    "je .Lpending",
    "fwait",
    "mov edi, 1",
    "mov eax, {exit}",
    "int 0x80",
    "ud2",
    // selectors(page, rounds): in each round, loads the user data selector into
    // all four registers and yields. Word 1 counts the rounds in which it saw
    // all four loaded, and word 2 those in which all four were 0 after the
    // yield. A timer tick can clear them during the load, so it repeats the
    // load until it has seen them. Then exit(0).
    ".global axiom_user_selectors",
    "axiom_user_selectors:",
    "mov rbx, rdi",
    "mov r12, rsi",
    "mov r13d, ss",
    ".Lload_selectors:",
    ".irp segment, ds, es, fs, gs",
    "mov \\segment, r13d",
    ".endr",
    ".irp segment, ds, es, fs, gs",
    "mov eax, \\segment",
    "cmp eax, r13d",
    "jne .Lload_selectors",
    ".endr",
    "inc qword ptr [rbx + 8]",
    "mov eax, {yield_}",
    "int 0x80",
    ".irp segment, ds, es, fs, gs",
    "mov eax, \\segment",
    "test eax, eax",
    "jnz .Lnot_cleared",
    ".endr",
    "inc qword ptr [rbx + 16]",
    ".Lnot_cleared:",
    "dec r12",
    "jnz .Lload_selectors",
    "jmp .Lvector_end",
    // read_selectors(): exit(ds | es | fs | gs).
    ".global axiom_user_read_selectors",
    "axiom_user_read_selectors:",
    "xor edi, edi",
    ".irp segment, ds, es, fs, gs",
    "mov eax, \\segment",
    "or edi, eax",
    ".endr",
    "mov eax, {exit}",
    "int 0x80",
    "ud2",
    ".endif",
    ".if {thread_fixture}",
    // arrive(record, value): stores what the thread starts with, and leaves.
    // Words: 0 rsi, 1 rsp, 2 rflags, 3 the other registers, 4 the word at
    // the thread pointer.
    ".global axiom_user_arrive",
    "axiom_user_arrive:",
    "mov [rdi], rsi",
    "mov [rdi + 8], rsp",
    "pushfq",
    "pop qword ptr [rdi + 16]",
    ".irp register, rbx, rcx, rdx, rbp, r8, r9, r10, r11, r12, r13, r14, r15",
    "or rax, \\register",
    ".endr",
    "mov [rdi + 24], rax",
    "mov rax, fs:[0]",
    "mov [rdi + 32], rax",
    "xor edi, edi",
    "mov eax, {thread_exit}",
    "int 0x80",
    "ud2",
    // pointer(own, end): the thread pointer is `own`, and the word there too.
    // Compares it until the word at `end` is not 0. Then it sets the pointer in
    // word 3 of `own`, and one that is refused, and leaves with 0 if that was
    // all as it should be. Words of `own`: 1 rounds, 2 whether to yield in each
    // round, 3 the next pointer, 4 the word there directly after the call, 5
    // after a yield, 6 after the refused call, 7 the status of that one.
    ".global axiom_user_pointer",
    "axiom_user_pointer:",
    "mov rbx, rdi",
    "mov r12, rsi",
    ".Lkeep_pointer:",
    "cmp fs:[0], rbx",
    "jne .Lother_pointer",
    "inc qword ptr [rbx + 8]",
    "cmp qword ptr [r12], 0",
    "jne .Lnext_pointer",
    "cmp qword ptr [rbx + 16], 0",
    "je .Lkeep_pointer",
    "mov eax, {yield_}",
    "int 0x80",
    "jmp .Lkeep_pointer",
    ".Lnext_pointer:",
    "mov rdi, [rbx + 24]",
    "mov eax, {set_pointer}",
    "int 0x80",
    "mov rcx, fs:[0]",
    "mov [rbx + 32], rcx",
    "mov edi, eax",
    "mov eax, {yield_}",
    "int 0x80",
    "mov rcx, fs:[0]",
    "mov [rbx + 40], rcx",
    "test edi, edi",
    "jnz .Lpointer_exit",
    "mov rdi, -1",
    "mov eax, {set_pointer}",
    "int 0x80",
    "mov [rbx + 56], rax",
    "mov rcx, fs:[0]",
    "mov [rbx + 48], rcx",
    "xor edi, edi",
    ".Lpointer_exit:",
    "mov eax, {thread_exit}",
    "int 0x80",
    "ud2",
    ".Lother_pointer:",
    "mov edi, 1",
    "jmp .Lpointer_exit",
    ".endif",
    ".if {register_fixture}",
    // poke(register, rounds): stores to a register of a device until that
    // faults, and counts the stores.
    ".global axiom_user_poke",
    "axiom_user_poke:",
    "mov dword ptr [rdi], 1",
    "inc qword ptr [rsi]",
    "jmp axiom_user_poke",
    ".endif",
    ".if {entry_fixture}",
    // Each of these sets AC, NT, DF, and TF, and the next instruction faults. TF asks for a
    // trap after an instruction that ends. A jump ends, and its target faults, so there TF
    // stays clear.
    ".macro axiom_flagged name:req, flags:req, instruction:vararg",
    ".global axiom_user_flagged_\\name",
    "axiom_user_flagged_\\name:",
    "push \\flags",
    "popfq",
    "\\instruction",
    "ud2",
    ".endm",
    "axiom_flagged step, {all_flags}, nop",
    "axiom_flagged icebp, {all_flags}, .byte 0xf1",
    "axiom_flagged breakpoint, {all_flags}, .byte 0xcc",
    "axiom_flagged divide, {all_flags}, div ecx",
    "axiom_flagged invalid, {all_flags}, ud2",
    "axiom_flagged privileged, {all_flags}, hlt",
    "axiom_flagged interrupt, {all_flags}, int 0x21",
    "axiom_flagged syscall, {all_flags}, syscall",
    "axiom_flagged sysenter, {all_flags}, sysenter",
    "axiom_flagged load, {all_flags}, mov rax, qword ptr [rdi]",
    "axiom_flagged store, {all_flags}, mov qword ptr [rdi], rax",
    "axiom_flagged jump, {steady_flags}, jmp rdi",
    ".purgem axiom_flagged",
    // steady(page, call): loads a value into each general register, sets AC, NT, and DF,
    // and looks at all of them until word 0 is set. If `call` is not 0 it also yields in
    // each round. Word 1 counts the rounds, word 2 has the address of the page, and word 3
    // the stack pointer. Then exit(0), or exit(1) if something has changed.
    ".global axiom_user_steady",
    "axiom_user_steady:",
    "mov rbx, rdi",
    "mov [rbx + 32], rsi",
    "mov [rbx + 16], rbx",
    "mov [rbx + 24], rsp",
    "mov rax, -0x11110001",
    "mov rcx, -0x11110002",
    "mov rdx, -0x11110003",
    "mov rsi, -0x11110004",
    "mov rdi, -0x11110005",
    "mov rbp, -0x11110006",
    ".irp number, 8, 9, 10, 11, 12, 13, 14, 15",
    "mov r\\number, -0x11110000 - \\number",
    ".endr",
    "push {steady_flags}",
    "popfq",
    ".Lsteady:",
    "cmp rax, -0x11110001",
    "jne .Lunsteady",
    "cmp rcx, -0x11110002",
    "jne .Lunsteady",
    "cmp rdx, -0x11110003",
    "jne .Lunsteady",
    "cmp rsi, -0x11110004",
    "jne .Lunsteady",
    "cmp rdi, -0x11110005",
    "jne .Lunsteady",
    "cmp rbp, -0x11110006",
    "jne .Lunsteady",
    ".irp number, 8, 9, 10, 11, 12, 13, 14, 15",
    "cmp r\\number, -0x11110000 - \\number",
    "jne .Lunsteady",
    ".endr",
    "cmp [rbx + 16], rbx",
    "jne .Lunsteady",
    "cmp [rbx + 24], rsp",
    "jne .Lunsteady",
    // The last comparison has set ZF and PF.
    "pushfq",
    "cmp qword ptr [rsp], {steady_flags} + 0x44",
    "lea rsp, [rsp + 8]",
    "jne .Lunsteady",
    "inc qword ptr [rbx + 8]",
    "cmp qword ptr [rbx], 0",
    "jne .Lsteady_end",
    "cmp qword ptr [rbx + 32], 0",
    "je .Lsteady",
    "mov eax, {yield_}",
    "int 0x80",
    "test rax, rax",
    "jnz .Lunsteady",
    "test rdx, rdx",
    "jnz .Lunsteady",
    "mov rax, -0x11110001",
    "mov rdx, -0x11110003",
    "jmp .Lsteady",
    ".Lsteady_end:",
    "xor edi, edi",
    "jmp .Lsteady_exit",
    ".Lunsteady:",
    "mov edi, 1",
    ".Lsteady_exit:",
    "mov eax, {exit}",
    "int 0x80",
    "ud2",
    ".endif",
    // proxy(mailbox): runs syscalls on request (test kernels drive it).
    // Mailbox words: 0 request sequence (written by the kernel), 1 done
    // sequence, 2 number, 3-7 rdi, rsi, rdx, r10, r8, 8 rax, 9 rdx.
    // Words 10 and 11 can each hold an address to read, right before and
    // right after the syscall. Word 12 gets what the second read found.
    // Word 13 can hold the address of a store after the syscall.
    // In the shared-memory case, word 14 starts a busy sender and counts how
    // often it had a full queue of requests without a reply. Word 15 supplies r9.
    // With nothing requested, it yields.
    ".global axiom_user_proxy",
    "axiom_user_proxy:",
    "mov rbx, rdi",
    "12:",
    "mov rax, [rbx]",
    "cmp rax, [rbx + 8]",
    "jne 13f",
    "mov eax, {yield_}",
    "int 0x80",
    "jmp 12b",
    "13:",
    ".if {busy_fixture}",
    "cmp qword ptr [rbx + 112], 0",
    "jne .Lbusy_start",
    ".endif",
    "mov rcx, [rbx + 80]",
    "test rcx, rcx",
    "jz 14f",
    "mov rcx, [rcx]",
    "14:",
    "mov rax, [rbx + 16]",
    "mov rdi, [rbx + 24]",
    "mov rsi, [rbx + 32]",
    "mov rdx, [rbx + 40]",
    "mov r10, [rbx + 48]",
    "mov r8, [rbx + 56]",
    "mov r9, [rbx + 120]",
    "int 0x80",
    "mov [rbx + 64], rax",
    "mov [rbx + 72], rdx",
    ".if {port_fixture}",
    // Word 28 requests an I/O read immediately after the syscall. Word 29
    // receives the register, and the high bit of the request can keep reading.
    "mov rcx, [rbx + 224]",
    "test ecx, ecx",
    "jz .Lio_done",
    "mov qword ptr [rbx + 224], 0",
    "mov edx, ecx",
    ".Lio_repeat:",
    "xor eax, eax",
    "bt ecx, 16",
    "jnc .Lio_wide",
    "in al, dx",
    "jmp .Lio_value",
    ".Lio_wide:",
    "bt ecx, 17",
    "jnc .Lio_string",
    "in ax, dx",
    "jmp .Lio_value",
    ".Lio_string:",
    "bt ecx, 19",
    "jnc .Lio_out",
    "lea rdi, [rbx + 240]",
    "mov r11d, ecx",
    "mov ecx, 1",
    "rep insb",
    "mov ecx, r11d",
    "jmp .Lio_value",
    ".Lio_out:",
    "bt ecx, 20",
    "jnc .Lio_dword",
    "lea rsi, [rbx + 240]",
    "mov r11d, ecx",
    "mov ecx, 1",
    "rep outsb",
    "mov ecx, r11d",
    "jmp .Lio_value",
    ".Lio_dword:",
    "in eax, dx",
    ".Lio_value:",
    "mov [rbx + 232], rax",
    "mov edx, [rbx + 248]",
    "test edx, edx",
    "jz .Lio_report",
    "mov qword ptr [rbx + 248], 0",
    ".global axiom_user_follow_port",
    "axiom_user_follow_port:",
    "in al, dx",
    ".Lio_report:",
    "mov edx, ecx",
    "mov rax, [rbx]",
    "mov [rbx + 8], rax",
    "test ecx, ecx",
    "js .Lio_repeat",
    ".Lio_done:",
    ".endif",
    "mov rcx, [rbx + 88]",
    "test rcx, rcx",
    "jz 15f",
    "mov rcx, [rcx]",
    "mov [rbx + 96], rcx",
    "15:",
    "mov rcx, [rbx + 104]",
    "test rcx, rcx",
    "jz 16f",
    "mov byte ptr [rcx], 42",
    "16:",
    "mov rax, [rbx]",
    "mov [rbx + 8], rax",
    "jmp 12b",
    ".if {busy_fixture}",
    // Send until as many requests as a queue holds have no reply, then drain the
    // replies. r12 counts these requests. With more of them the replies might not
    // fit their queue, and the service would close the channel. A zero wait
    // timeout lets the sender keep its place even without a reply.
    ".Lbusy_start:",
    "xor r12d, r12d",
    ".Lbusy_send:",
    "cmp r12, {queue_messages}",
    "je .Lbusy_full",
    "mov rdi, [rbx + 24]",
    "mov rsi, [rbx + 32]",
    "mov rdx, [rbx + 40]",
    "mov r10, [rbx + 48]",
    "mov r8, [rbx + 56]",
    "mov eax, {send}",
    "int 0x80",
    "test eax, eax",
    "jnz .Lbusy_exit",
    "inc r12",
    "jmp .Lbusy_send",
    ".Lbusy_full:",
    "inc qword ptr [rbx + 112]",
    ".Lbusy_drain:",
    "lea rdi, [rbx + 24]",
    "mov esi, 1",
    "xor edx, edx",
    "mov eax, {wait_any}",
    "int 0x80",
    "cmp eax, {timed_out}",
    "je .Lbusy_yield",
    "test eax, eax",
    "jnz .Lbusy_exit",
    "mov rdi, [rbx + 24]",
    "lea rsi, [rbx + 128]",
    "mov edx, {message_bytes}",
    "xor r10d, r10d",
    "xor r8d, r8d",
    "lea r9, [rbx + 384]",
    "mov eax, {receive}",
    "int 0x80",
    "test eax, eax",
    "jnz .Lbusy_exit",
    "dec r12",
    "jmp .Lbusy_drain",
    ".Lbusy_exit:",
    "mov edi, eax",
    "mov eax, {exit}",
    "int 0x80",
    "ud2",
    ".Lbusy_yield:",
    "mov eax, {yield_}",
    "int 0x80",
    "jmp .Lbusy_send",
    ".endif",
    ".global axiom_user_end",
    "axiom_user_end:",
    ".popsection",
    write = const WRITE,
    exit = const EXIT,
    close = const CLOSE,
    duplicate = const DUPLICATE,
    read = const READ,
    sleep = const SLEEP,
    yield_ = const YIELD,
    thread_fixture = const cfg!(feature = "test-threads") as u8,
    port_fixture = const cfg!(feature = "test-udev-negative") as u8,
    register_fixture = const cfg!(feature = "test-udev-negative") as u8,
    thread_exit = const THREAD_EXIT,
    set_pointer = const THREAD_SET_POINTER,
    vector_fixture = const cfg!(feature = "test-fpu-preempt") as u8,
    smp_fixture = const cfg!(feature = "test-smp") as u8,
    smp_stress = const cfg!(feature = "test-smp-stress") as u8,
    smp_unmap_fixture = const cfg!(feature = "test-smp-unmap") as u8,
    delegate_smp_fixture = const cfg!(feature = "test-delegate-smp") as u8,
    busy_fixture = const cfg!(feature = "test-shm") as u8,
    entry_fixture = const cfg!(feature = "test-exceptions") as u8,
    all_flags = const ALL_FLAGS,
    steady_flags = const STEADY_FLAGS,
    send = const abi::syscall::CHANNEL_SEND,
    receive = const abi::syscall::CHANNEL_RECEIVE,
    wait_any = const WAIT_ANY,
    queue_messages = const QUEUE_MESSAGES,
    timed_out = const AxiomError::TimedOut.code(),
    message_bytes = const MAX_BYTES,
);

unsafe extern "C" {
    static axiom_user_start: u8;
    static axiom_user_end: u8;
    static axiom_user_hello: u8;
    static axiom_user_probe: u8;
    #[cfg(feature = "test-smp-stress")]
    static axiom_user_smp_barrier: u8;
    static axiom_user_spin: u8;
    #[cfg(feature = "test-smp")]
    static axiom_user_smp_hold: u8;
    #[cfg(feature = "test-smp-unmap")]
    static axiom_user_load_and_wait: u8;
    #[cfg(feature = "test-delegate-smp")]
    static axiom_user_delegate_counter: u8;
    #[cfg(feature = "test-delegate-smp")]
    static axiom_user_delegate_touch: u8;
    static axiom_user_invalid_opcode: u8;
    static axiom_user_privileged: u8;
    static axiom_user_divide_by_zero: u8;
    static axiom_user_bad_stack: u8;
    static axiom_user_load_ss: u8;
    static axiom_user_dup_write: u8;
    static axiom_user_close_twice: u8;
    static axiom_user_reader: u8;
    static axiom_user_sleeper: u8;
    static axiom_user_simd: u8;
    static axiom_user_x87: u8;
    static axiom_user_avx: u8;
    static axiom_user_xgetbv: u8;
    static axiom_user_read_base: u8;
    static axiom_user_proxy: u8;
    #[cfg(feature = "test-udev-negative")]
    static axiom_user_follow_port: u8;
    static axiom_user_load: u8;
    static axiom_user_store: u8;
    static axiom_user_jump: u8;
}

#[cfg(feature = "test-fpu-preempt")]
unsafe extern "C" {
    static axiom_user_keep: u8;
    static axiom_user_calls: u8;
    static axiom_user_initial: u8;
    static axiom_user_pending: u8;
    static axiom_user_selectors: u8;
    static axiom_user_read_selectors: u8;
}

#[cfg(feature = "test-exceptions")]
unsafe extern "C" {
    static axiom_user_flagged_step: u8;
    static axiom_user_flagged_icebp: u8;
    static axiom_user_flagged_breakpoint: u8;
    static axiom_user_flagged_divide: u8;
    static axiom_user_flagged_invalid: u8;
    static axiom_user_flagged_privileged: u8;
    static axiom_user_flagged_interrupt: u8;
    static axiom_user_flagged_syscall: u8;
    static axiom_user_flagged_sysenter: u8;
    static axiom_user_flagged_load: u8;
    static axiom_user_flagged_store: u8;
    static axiom_user_flagged_jump: u8;
    static axiom_user_steady: u8;
}

#[cfg(feature = "test-threads")]
unsafe extern "C" {
    static axiom_user_arrive: u8;
    static axiom_user_pointer: u8;
}

#[cfg(feature = "test-udev-negative")]
unsafe extern "C" {
    static axiom_user_poke: u8;
}

/// An instruction that faults with AC, NT, and DF set, and with TF apart from the jump.
#[cfg(feature = "test-exceptions")]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Flagged {
    /// `nop`, after which TF takes effect.
    Step,
    /// The one byte `int1`, which any ring may use.
    Icebp,
    Breakpoint,
    /// Divides by the fourth argument.
    Divide,
    Invalid,
    /// `hlt`.
    Privileged,
    /// `int 0x21`, whose gate is only for the kernel.
    Interrupt,
    Syscall,
    Sysenter,
    /// Reads at the first argument.
    Load,
    /// Writes there.
    Store,
    /// Jumps there.
    Jump,
}

#[cfg(feature = "test-exceptions")]
impl Flagged {
    /// Bytes in front of the instruction: a push of four bytes and `popfq`.
    pub(crate) const FLAGS_BYTES: u64 = 6;
    /// The vector of [`Self::Interrupt`].
    pub(crate) const INTERRUPT_VECTOR: u8 = 0x21;

    fn symbol(self) -> *const u8 {
        match self {
            Self::Step => &raw const axiom_user_flagged_step,
            Self::Icebp => &raw const axiom_user_flagged_icebp,
            Self::Breakpoint => &raw const axiom_user_flagged_breakpoint,
            Self::Divide => &raw const axiom_user_flagged_divide,
            Self::Invalid => &raw const axiom_user_flagged_invalid,
            Self::Privileged => &raw const axiom_user_flagged_privileged,
            Self::Interrupt => &raw const axiom_user_flagged_interrupt,
            Self::Syscall => &raw const axiom_user_flagged_syscall,
            Self::Sysenter => &raw const axiom_user_flagged_sysenter,
            Self::Load => &raw const axiom_user_flagged_load,
            Self::Store => &raw const axiom_user_flagged_store,
            Self::Jump => &raw const axiom_user_flagged_jump,
        }
    }
}

/// An entry point in the program image.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Program {
    /// `hello(console)`: writes "hello from ring 3", exits 7.
    Hello,
    /// `probe(number, a0, a1, a2)`: one syscall, exits with its status.
    Probe,
    #[cfg(feature = "test-smp-stress")]
    SmpBarrier,
    /// `spin(iterations)`: loops in ring 3, exits 0.
    Spin,
    #[cfg(feature = "test-smp")]
    SmpHold,
    #[cfg(feature = "test-smp-unmap")]
    LoadAndWait,
    #[cfg(feature = "test-delegate-smp")]
    DelegateCounter,
    #[cfg(feature = "test-delegate-smp")]
    DelegateTouch,
    InvalidInstruction,
    /// Executes `hlt` (#GP in ring 3).
    Privileged,
    DivideByZero,
    /// Pushes onto a non-canonical stack: #SS on hardware, #GP under
    /// QEMU TCG.
    BadStack,
    /// Loads SS with the selector in `rdi`.
    LoadSs,
    /// `dup_write(console, rights)`: duplicate, then write through the copy.
    DupWrite,
    /// `close_twice(handle)`: close twice, then write; packed statuses.
    CloseTwice,
    /// `reader(console)`: read a line, echo it as "got: …", exit(count).
    Reader,
    /// `sleeper(ticks)`: sleep, then exit(status).
    Sleeper,
    /// Adds 3 and 4 with SSE2 and exits with the sum.
    Simd,
    /// Adds 1 and 1 with x87 and exits with the sum.
    X87,
    /// Executes an AVX instruction (#UD while `OSXSAVE` is off).
    Avx,
    /// Executes `xgetbv` (#UD while `OSXSAVE` is off).
    Xgetbv,
    /// Executes `rdfsbase` (#UD while `FSGSBASE` is off).
    ReadBase,
    /// `keep(page)`: keeps the registers in the page until told to end.
    #[cfg(feature = "test-fpu-preempt")]
    Keep,
    /// `calls(page)`: keeps registers across the call in the page, until told
    /// to end.
    #[cfg(feature = "test-fpu-preempt")]
    Calls,
    /// `initial(page)`: compares the registers it starts with.
    #[cfg(feature = "test-fpu-preempt")]
    Initial,
    /// `pending(page)`: holds a pending x87 error until told to end.
    #[cfg(feature = "test-fpu-preempt")]
    Pending,
    /// `selectors(page, rounds)`: loads selectors, yields, and reads them.
    #[cfg(feature = "test-fpu-preempt")]
    Selectors,
    /// Exits with the selectors it starts with.
    #[cfg(feature = "test-fpu-preempt")]
    ReadSelectors,
    /// Sets flags, and faults.
    #[cfg(feature = "test-exceptions")]
    Flagged(Flagged),
    /// `steady(page, call)`: keeps every general register and the flags until told to end.
    #[cfg(feature = "test-exceptions")]
    Steady,
    /// `arrive(record, value)`: stores the registers it starts with.
    #[cfg(feature = "test-threads")]
    Arrive,
    /// `pointer(own, end)`: keeps its thread pointer until told to end, and
    /// then sets another one.
    #[cfg(feature = "test-threads")]
    Pointer,
    /// `poke(register, rounds)`: stores to a register until that faults.
    #[cfg(feature = "test-udev-negative")]
    Poke,
    /// `proxy(mailbox)`: makes the syscalls the kernel posts to the
    /// mailbox page, forever.
    Proxy,
    /// Reads 8 bytes at the address in `rdi`.
    Load,
    /// Writes 8 bytes at the address in `rdi`.
    Store,
    /// Jumps to the address in `rdi`.
    Jump,
}

/// The whole program image.
pub(crate) fn image() -> &'static [u8] {
    let start = &raw const axiom_user_start;
    let end = &raw const axiom_user_end;
    // SAFETY: the two symbols delimit the bytes emitted by the
    // `global_asm!` block above, in this binary's read-only data.
    unsafe { core::slice::from_raw_parts(start, end as usize - start as usize) }
}

/// Offset of `program`'s entry point from the start of the image.
pub(crate) fn offset(program: Program) -> u64 {
    let symbol = match program {
        Program::Hello => &raw const axiom_user_hello,
        Program::Probe => &raw const axiom_user_probe,
        #[cfg(feature = "test-smp-stress")]
        Program::SmpBarrier => &raw const axiom_user_smp_barrier,
        Program::Spin => &raw const axiom_user_spin,
        #[cfg(feature = "test-smp")]
        Program::SmpHold => &raw const axiom_user_smp_hold,
        #[cfg(feature = "test-smp-unmap")]
        Program::LoadAndWait => &raw const axiom_user_load_and_wait,
        #[cfg(feature = "test-delegate-smp")]
        Program::DelegateCounter => &raw const axiom_user_delegate_counter,
        #[cfg(feature = "test-delegate-smp")]
        Program::DelegateTouch => &raw const axiom_user_delegate_touch,
        Program::InvalidInstruction => &raw const axiom_user_invalid_opcode,
        Program::Privileged => &raw const axiom_user_privileged,
        Program::DivideByZero => &raw const axiom_user_divide_by_zero,
        Program::BadStack => &raw const axiom_user_bad_stack,
        Program::LoadSs => &raw const axiom_user_load_ss,
        Program::DupWrite => &raw const axiom_user_dup_write,
        Program::CloseTwice => &raw const axiom_user_close_twice,
        Program::Reader => &raw const axiom_user_reader,
        Program::Sleeper => &raw const axiom_user_sleeper,
        Program::Simd => &raw const axiom_user_simd,
        Program::X87 => &raw const axiom_user_x87,
        Program::Avx => &raw const axiom_user_avx,
        Program::Xgetbv => &raw const axiom_user_xgetbv,
        Program::ReadBase => &raw const axiom_user_read_base,
        #[cfg(feature = "test-fpu-preempt")]
        Program::Keep => &raw const axiom_user_keep,
        #[cfg(feature = "test-fpu-preempt")]
        Program::Calls => &raw const axiom_user_calls,
        #[cfg(feature = "test-fpu-preempt")]
        Program::Initial => &raw const axiom_user_initial,
        #[cfg(feature = "test-fpu-preempt")]
        Program::Pending => &raw const axiom_user_pending,
        #[cfg(feature = "test-fpu-preempt")]
        Program::Selectors => &raw const axiom_user_selectors,
        #[cfg(feature = "test-fpu-preempt")]
        Program::ReadSelectors => &raw const axiom_user_read_selectors,
        #[cfg(feature = "test-exceptions")]
        Program::Flagged(flagged) => flagged.symbol(),
        #[cfg(feature = "test-exceptions")]
        Program::Steady => &raw const axiom_user_steady,
        #[cfg(feature = "test-threads")]
        Program::Arrive => &raw const axiom_user_arrive,
        #[cfg(feature = "test-threads")]
        Program::Pointer => &raw const axiom_user_pointer,
        #[cfg(feature = "test-udev-negative")]
        Program::Poke => &raw const axiom_user_poke,
        Program::Proxy => &raw const axiom_user_proxy,
        Program::Load => &raw const axiom_user_load,
        Program::Store => &raw const axiom_user_store,
        Program::Jump => &raw const axiom_user_jump,
    };
    (symbol as usize - &raw const axiom_user_start as usize) as u64
}

#[cfg(feature = "test-udev-negative")]
pub(super) fn follow_port_offset() -> u64 {
    let start = &raw const axiom_user_start;
    let follow = &raw const axiom_user_follow_port;
    (follow as usize - start as usize) as u64
}
