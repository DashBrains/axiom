//! Ring-3 serving program for the `tickets` QEMU test case (ADR 0050).
//!
//! Runs in three modes selected by its start argument:
//! - `direct`: creates a foreign child itself, maps code and data in the wide
//!   foreign range, serves its start, 100 `int 0x80` calls, a page fault, and a
//!   second thread in the running child, checks vector and base preservation,
//!   and starts a second child from the first child's registers.
//! - `launcher`: sends a `WRITE`-only port copy to `foreign-launcher`, receives
//!   the started child and address space handles, maps the code, serves the
//!   child, and checks its exit record.
//! - `copy`: reads a forwarded write buffer and writes a result the child checks.

#![no_std]
#![no_main]
#![expect(
    unsafe_code,
    reason = "maps freshly created memory objects to copy foreign machine code into them"
)]

use user_runtime::abi::arch::x86_64::Registers;
use user_runtime::abi::conditions::Conditions;
use user_runtime::abi::fault::{
    ADDRESS_VALID, EVENT_FAULT, EVENT_START, EVENT_SYSCALL, PROCESS_FOREIGN, SYSCALL_INSTRUCTION,
    SYSCALL_INT80,
};
use user_runtime::abi::memory::{MapRequest, Permissions};
use user_runtime::abi::process::{ExitInfo, Name, ProcessRequest};
use user_runtime::abi::thread::ThreadExit;
use user_runtime::abi::user::PAGE_SIZE;
use user_runtime::abi::version::Version;
use user_runtime::abi::{AxiomError, Rights};
use user_runtime::memory::{self, AddressSpace, Afterward};
use user_runtime::{
    Deadline, FaultAction, FaultAddress, MessageTransfer, OwnedHandle, Received, Start,
    channel_receive, channel_send, fault_answer, fault_memory_read, fault_memory_write,
    fault_port_create, fault_receive, object_wait, process_create, process_end, process_exit_info,
    process_install, thread_create_for, thread_start_foreign, thread_wait,
};

const FOREIGN_START: u64 = 0x1_0000;
const FOREIGN_END: u64 = (1 << 46) - PAGE_SIZE;

const CODE_ADDR: u64 = 0x1000_0000_0000;
const DATA_ADDR: u64 = 0x1000_0000_2000;
const FAULT_ADDR: u64 = DATA_ADDR + PAGE_SIZE;
const STACK_TOP: u64 = DATA_ADDR + PAGE_SIZE - 16;

const FS_WORD: u64 = 0x1357_9bdf_2468_ace0;
const GS_WORD: u64 = 0x2468_ace0_1357_9bdf;
const VECTOR_SENTINEL: u64 = 0x5a77_ef10_6843_1234;
const SECOND_VECTOR: u64 = 0x1122_3344_5566_7788;
const CALL_COUNT: u64 = 100;
const DONE_CALL: u64 = 0x9999;
const SYSCALL_DONE_CALL: u64 = 0x8888;
const WORKER_CALL: u64 = 0x7777;
const FAULT_VALUE: u64 = 0x4242;
const ANSWER_RCX: u64 = 0xaaaa_bbbb_cccc_dddd;
const ANSWER_R11: u64 = 0x1111_2222_3333_4444;

const USER_FLAGS: u64 = 0x24_0dd5;
const INITIAL_FLAGS: u64 = 0x202;

/// Foreign thread 1 machine code:
/// 1. Checks initial x87 CW (0x037f), MXCSR (0x1f80), and xmm0 == 0.
/// 2. Loads xmm0 = rdi, xmm1 = rbx.
/// 3. Checks fs:[0] == [data + 16] and gs:[0] == [data + 24] (we compare against r8/r9).
/// 4. Loops rcx from 100 down to 1:
///    - sets rax = rcx (iteration 2 uses rax = 2, matching native EXIT)
///    - int 0x80
///    - verifies rax == rcx + 0x1000
/// 5. Stores r10 (0x4242) to [rsi] (FAULT_ADDR, unmapped page -> page fault).
/// 6. Verifies xmm0 == rdi, xmm1 == rbx, fs:[0] == r8, gs:[0] == r9, [rsi] == r10.
/// 7. Sets rax = 0x9999, executes int 0x80.
/// 8. Any failure hits ud2.
const MAIN_CODE: &[u8] = &[
    // 0..13: fnstcw [rsp - 8]; cmp word ptr [rsp - 8], 0x037f; jne fail (97)
    0xd9, 0x7c, 0x24, 0xf8, 0x66, 0x81, 0x7c, 0x24, 0xf8, 0x7f, 0x03, 0x75, 0x54,
    // 13..28: stmxcsr [rsp - 8]; cmp dword ptr [rsp - 8], 0x1f80; jne fail (97)
    0x0f, 0xae, 0x5c, 0x24, 0xf8, 0x81, 0x7c, 0x24, 0xf8, 0x80, 0x1f, 0x00, 0x00, 0x75, 0x45,
    // 28..38: movq rax, xmm0; test rax, rax; jnz fail (97)
    0x66, 0x48, 0x0f, 0x7e, 0xc0, 0x48, 0x85, 0xc0, 0x75, 0x3b,
    // 38..48: movq xmm0, rdi; movq xmm1, rbx
    0x66, 0x48, 0x0f, 0x6e, 0xc7, 0x66, 0x48, 0x0f, 0x6e, 0xcb,
    // 48..59: cmp qword ptr fs:[0], r8; jne fail (97)
    0x64, 0x4c, 0x39, 0x04, 0x25, 0x00, 0x00, 0x00, 0x00, 0x75, 0x26,
    // 59..70: cmp qword ptr gs:[0], r9; jne fail (97)
    0x65, 0x4c, 0x39, 0x0c, 0x25, 0x00, 0x00, 0x00, 0x00, 0x75, 0x1b,
    // 70..75: loop: mov rax, rcx; int 0x80
    0x48, 0x89, 0xc8, 0xcd, 0x80,
    // 75..87: lea rdx, [rcx + 0x1000]; cmp rax, rdx; jne fail (97)
    0x48, 0x8d, 0x91, 0x00, 0x10, 0x00, 0x00, 0x48, 0x39, 0xd0, 0x75, 0x0a,
    // 87..92: dec rcx; jnz loop (70 - 92 = -22 = 0xea)
    0x48, 0xff, 0xc9, 0x75, 0xea, // 92..97: mov [rsi], r10; jmp verify (99)
    0x4c, 0x89, 0x16, 0xeb, 0x02, // 97..99: fail: ud2
    0x0f, 0x0b, // 99..109: verify: movq rax, xmm0; cmp rax, rdi; jne fail (97)
    0x66, 0x48, 0x0f, 0x7e, 0xc0, 0x48, 0x39, 0xf8, 0x75, 0xf4,
    // 109..119: movq rax, xmm1; cmp rax, rbx; jne fail (97)
    0x66, 0x48, 0x0f, 0x7e, 0xc8, 0x48, 0x39, 0xd8, 0x75, 0xea,
    // 119..130: cmp qword ptr fs:[0], r8; jne fail (97)
    0x64, 0x4c, 0x39, 0x04, 0x25, 0x00, 0x00, 0x00, 0x00, 0x75, 0xdf,
    // 130..141: cmp qword ptr gs:[0], r9; jne fail (97)
    0x65, 0x4c, 0x39, 0x0c, 0x25, 0x00, 0x00, 0x00, 0x00, 0x75, 0xd4,
    // 141..146: cmp [rsi], r10; jne fail (97)
    0x4c, 0x39, 0x16, 0x75, 0xcf, // 146..155: mov eax, 0x9999; int 0x80; ud2
    0xb8, 0x99, 0x99, 0x00, 0x00, 0xcd, 0x80, 0x0f, 0x0b,
];

/// Foreign thread 1 `syscall` loop (at CODE_ADDR + 0x100):
/// 1. Loops `r12` from 100 down to 1:
///    - sets `rax = r12` (iteration 1 uses `rax = 1`, matching native EXIT)
///    - executes `syscall`
///    - verifies `rax == r12 + 0x2000`, `rcx == r13`, `r11 == r14`
/// 2. Verifies `xmm0 == rdi`, `xmm1 == rbx`, `fs:[0] == r8`, `gs:[0] == r9`.
/// 3. Sets `rax = 0x8888`, executes `syscall`.
/// 4. Any failure hits `ud2`.
const SYSCALL_LOOP_CODE: &[u8] = &[
    // 0..3: loop: mov rax, r12
    0x4c, 0x89, 0xe0, // 3..5: syscall
    0x0f, 0x05, // 5..8: mov rdx, r12
    0x4c, 0x89, 0xe2, // 8..15: add rdx, 0x2000
    0x48, 0x81, 0xc2, 0x00, 0x20, 0x00, 0x00, // 15..18: cmp rax, rdx
    0x48, 0x39, 0xd0, // 18..20: jne fail (84)
    0x75, 0x40, // 20..23: cmp rcx, r13
    0x4c, 0x39, 0xe9, // 23..25: jne fail (84)
    0x75, 0x3b, // 25..28: cmp r11, r14
    0x4d, 0x39, 0xf3, // 28..30: jne fail (84)
    0x75, 0x36, // 30..33: dec r12
    0x49, 0xff, 0xcc, // 33..35: jnz loop (0)
    0x75, 0xdd, // 35..45: movq rax, xmm0; cmp rax, rdi; jne fail (84)
    0x66, 0x48, 0x0f, 0x7e, 0xc0, 0x48, 0x39, 0xf8, 0x75, 0x27,
    // 45..55: movq rax, xmm1; cmp rax, rbx; jne fail (84)
    0x66, 0x48, 0x0f, 0x7e, 0xc8, 0x48, 0x39, 0xd8, 0x75, 0x1d,
    // 55..66: cmp qword ptr fs:[0], r8; jne fail (84)
    0x64, 0x4c, 0x39, 0x04, 0x25, 0x00, 0x00, 0x00, 0x00, 0x75, 0x12,
    // 66..77: cmp qword ptr gs:[0], r9; jne fail (84)
    0x65, 0x4c, 0x39, 0x0c, 0x25, 0x00, 0x00, 0x00, 0x00, 0x75, 0x07,
    // 77..84: mov eax, 0x8888; syscall
    0xb8, 0x88, 0x88, 0x00, 0x00, 0x0f, 0x05, // 84..86: fail: ud2
    0x0f, 0x0b,
];

const SYSCALL_LOOP_OFFSET: u64 = 0x100;
const SYSCALL_LOOP_ADDR: u64 = CODE_ADDR + SYSCALL_LOOP_OFFSET;

/// Worker thread / launched child machine code:
/// Reads live ring-3 RFLAGS into `rdx`, checks kernel-owned bits
/// (bit 1=1, IF=1, IOPL=0, NT=0, RF=0, VM=0), then executes `int 0x80` with
/// `rax = 0x7777`.
const WORKER_CODE: &[u8] = &[
    // pushfq; pop rdx; mov rax, rdx; and eax, 0x37202; cmp eax, 0x202; jne fail
    0x9c, // pushfq
    0x5a, // pop rdx
    0x48, 0x89, 0xd0, // mov rax, rdx
    0x25, 0x02, 0x72, 0x03, 0x00, // and eax, 0x37202
    0x3d, 0x02, 0x02, 0x00, 0x00, // cmp eax, 0x202
    0x75, 0x07, // jne +7 -> ud2
    // mov eax, 0x7777; int 0x80
    0xb8, 0x77, 0x77, 0x00, 0x00, // mov eax, 0x7777
    0xcd, 0x80, // int 0x80
    0x0f, 0x0b, // ud2
];

const WORKER_OFFSET: u64 = 0x200;
const WORKER_ADDR: u64 = CODE_ADDR + WORKER_OFFSET;

user_runtime::main!(run);

fn run(start: &Start) -> u64 {
    let result = match start.args() {
        Some("launcher") => run_launcher_mode(start),
        Some("copy") => run_copy_mode(),
        _ => run_direct_mode(),
    };
    match result {
        Ok(()) => 0,
        Err(error) => u64::from(error.code()),
    }
}

fn run_copy_mode() -> Result<(), AxiomError> {
    const WRITE_CALL: u64 = 4;
    const MESSAGE: &[u8] = b"hello from the child";
    // mov eax, 4; int 0x80; cmp [rdi], rdx; jne fail;
    // mov eax, 0x9999; int 0x80; fail: ud2
    const CODE: &[u8] = &[
        0xb8, 0x04, 0x00, 0x00, 0x00, 0xcd, 0x80, 0x48, 0x39, 0x17, 0x75, 0x07, 0xb8, 0x99, 0x99,
        0x00, 0x00, 0xcd, 0x80, 0x0f, 0x0b,
    ];
    let port = fault_port_create()?;
    let child = process_create(&ProcessRequest {
        job: 0,
        fault_port: u64::from(port.as_handle()?.to_raw()),
        version: Version::new(0, 0),
        flags: 0,
        name: Name::new("foreign-copy")?,
    })?;

    let own = AddressSpace::own()?;
    let code = OwnedHandle::adopt(memory::create(
        PAGE_SIZE,
        Rights::READ | Rights::WRITE | Rights::EXECUTE,
    )?);
    let temporary = map_anywhere((&own, &code), PAGE_SIZE, Permissions::READ_WRITE)?;
    let base = usize::try_from(temporary).map_err(|_| AxiomError::InvalidArgument)?;
    // SAFETY: this thread owns the new writable page and both byte ranges fit inside it.
    unsafe {
        core::ptr::copy_nonoverlapping(
            CODE.as_ptr(),
            core::ptr::with_exposed_provenance_mut(base),
            CODE.len(),
        );
    }
    // SAFETY: this thread owns the new writable page and the string follows the code.
    unsafe {
        core::ptr::copy_nonoverlapping(
            MESSAGE.as_ptr(),
            core::ptr::with_exposed_provenance_mut(base + CODE.len()),
            MESSAGE.len(),
        );
    }
    // SAFETY: this thread keeps no references to the temporary mapping.
    unsafe { own.unmap(temporary, PAGE_SIZE, Afterward::Free) }?;
    map_object(
        (&child.address_space, &code),
        (0, PAGE_SIZE, CODE_ADDR),
        Permissions::READ_EXECUTE,
    )?;

    let data = OwnedHandle::adopt(memory::create(PAGE_SIZE, Rights::READ | Rights::WRITE)?);
    map_object(
        (&child.address_space, &data),
        (0, PAGE_SIZE, DATA_ADDR),
        Permissions::READ_WRITE,
    )?;
    let thread = thread_create_for(Some(&child.process), None)?;
    thread_start_foreign(&thread)?;
    let mut regs = Registers::default();
    let start = receive_next(&port, &mut regs)?;
    assert_eq!(start.event, EVENT_START);
    let entry = Registers {
        rip: CODE_ADDR,
        rsi: CODE_ADDR + CODE.len() as u64,
        rdi: DATA_ADDR,
        rdx: MESSAGE.len() as u64,
        rsp: STACK_TOP,
        rflags: INITIAL_FLAGS,
        ..Registers::default()
    };
    fault_answer(&port, start.ticket, FaultAction::Resume(Some(&entry)))?;

    let report = receive_next(&port, &mut regs)?;
    assert_eq!(
        (report.event, report.detail, regs.rax),
        (EVENT_SYSCALL, SYSCALL_INT80, WRITE_CALL)
    );
    assert_eq!(regs.rdx, MESSAGE.len() as u64);
    let mut buffer = [0u8; MESSAGE.len()];
    let source = FaultAddress {
        ticket: report.ticket,
        address: regs.rsi,
    };
    fault_memory_read(&port, source, &mut buffer)?;
    assert_eq!(&buffer, MESSAGE);
    let destination = FaultAddress {
        ticket: report.ticket,
        address: regs.rdi,
    };
    fault_memory_write(&port, destination, &regs.rdx.to_le_bytes())?;
    fault_answer(&port, report.ticket, FaultAction::Resume(None))?;
    let done = receive_next(&port, &mut regs)?;
    assert_eq!(
        (done.event, regs.rax),
        (EVENT_SYSCALL, DONE_CALL),
        "child completion report {done:?}"
    );
    fault_answer(&port, done.ticket, FaultAction::EndThread)?;
    object_wait(
        child.process.as_handle()?,
        Conditions::SETTLED,
        Deadline::NEVER,
    )?;
    assert_eq!(process_exit_info(&child.process)?, ExitInfo::Exited(0));
    Ok(())
}

fn run_direct_mode() -> Result<(), AxiomError> {
    let port = fault_port_create()?;
    let request = ProcessRequest {
        job: 0,
        fault_port: u64::from(port.as_handle()?.to_raw()),
        version: Version::new(0, 0),
        flags: 0,
        name: Name::new("foreign-child")?,
    };
    let child = process_create(&request)?;
    assert_eq!(child.entry_library, 0);

    let info = child.address_space.info()?;
    assert_eq!((info.lowest, info.end), (FOREIGN_START, FOREIGN_END));

    // A foreign process cannot receive handles, even before its first start.
    let port_copy = port.duplicate(Rights::WRITE | Rights::TRANSFER | Rights::DUPLICATE)?;
    let mut installed = [0u64; 1];
    let mut transfers = [MessageTransfer::Copy(&port_copy, Rights::WRITE)];
    assert_eq!(
        process_install(&child.process, &mut transfers, &mut installed),
        Err(AxiomError::Unsupported)
    );

    let code_obj = prepare_code_object()?;
    let data_obj = prepare_data_object()?;
    map_object(
        (&child.address_space, &code_obj),
        (0, PAGE_SIZE, CODE_ADDR),
        Permissions::READ_EXECUTE,
    )?;
    child.address_space.reserve(DATA_ADDR, 2 * PAGE_SIZE)?;
    map_in_reserved(
        (&child.address_space, &data_obj),
        (0, PAGE_SIZE, DATA_ADDR),
        Permissions::READ_WRITE,
    )?;

    let thread1 = thread_create_for(Some(&child.process), Some(Name::new("main")?))?;
    thread_start_foreign(&thread1)?;

    // Start report for thread 1.
    let mut regs = Registers::default();
    let start_report = receive_next(&port, &mut regs)?;
    assert_eq!(
        (
            start_report.event,
            start_report.class,
            start_report.cause,
            start_report.access,
            start_report.address,
            start_report.instruction,
            start_report.detail,
            start_report.flags,
        ),
        (EVENT_START, 0, 0, 0, 0, 0, 0, PROCESS_FOREIGN)
    );
    assert_eq!(start_report.process, child.process.info()?.label);
    assert_eq!(start_report.thread, thread1.info()?.label);
    assert_eq!(
        regs,
        Registers {
            rflags: INITIAL_FLAGS,
            ..Registers::default()
        }
    );

    let initial = Registers {
        rax: 0,
        rbx: SECOND_VECTOR,
        rcx: CALL_COUNT,
        rdx: 0,
        rsi: FAULT_ADDR,
        rdi: VECTOR_SENTINEL,
        rbp: 0,
        rsp: STACK_TOP,
        r8: FS_WORD,
        r9: GS_WORD,
        r10: FAULT_VALUE,
        r11: 0,
        r12: 0,
        r13: 0,
        r14: 0,
        r15: 0,
        rip: CODE_ADDR,
        // Flip every kernel-owned bit; the kernel ignores them and supplies 0x202.
        rflags: (!USER_FLAGS) | INITIAL_FLAGS | 1,
        fs_base: DATA_ADDR,
        gs_base: DATA_ADDR + 8,
    };
    fault_answer(
        &port,
        start_report.ticket,
        FaultAction::Resume(Some(&initial)),
    )?;

    // Serve 100 int 0x80 calls.
    for remaining in (1..=CALL_COUNT).rev() {
        let report = receive_next(&port, &mut regs)?;
        assert_eq!(
            (
                report.event,
                report.class,
                report.cause,
                report.access,
                report.address,
                report.detail,
                report.flags,
            ),
            (EVENT_SYSCALL, 0, 0, 0, 0, SYSCALL_INT80, PROCESS_FOREIGN)
        );
        assert_eq!(report.instruction, regs.rip);
        assert_eq!(report.thread, start_report.thread);
        assert_eq!((regs.rax, regs.rcx), (remaining, remaining));
        assert_eq!((regs.fs_base, regs.gs_base), (DATA_ADDR, DATA_ADDR + 8));

        regs.rax = remaining + 0x1000;
        fault_answer(&port, report.ticket, FaultAction::Resume(Some(&regs)))?;
    }

    // Serve the page fault at FAULT_ADDR, map the page, and resume without registers.
    let fault = receive_next(&port, &mut regs)?;
    assert_eq!(
        (
            fault.event,
            fault.class,
            fault.cause,
            fault.access,
            fault.address,
            fault.flags,
        ),
        (
            EVENT_FAULT,
            1,
            1,
            2,
            FAULT_ADDR,
            ADDRESS_VALID | PROCESS_FOREIGN
        )
    );
    assert_eq!(fault.instruction, regs.rip);
    map_in_reserved(
        (&child.address_space, &data_obj),
        (PAGE_SIZE, PAGE_SIZE, FAULT_ADDR),
        Permissions::READ_WRITE,
    )?;
    fault_answer(&port, fault.ticket, FaultAction::Resume(None))?;

    // Final int 0x80 from MAIN_CODE, then run 100 calls through `syscall`.
    let done = receive_next(&port, &mut regs)?;
    assert_eq!(done.event, EVENT_SYSCALL);
    assert_eq!(done.detail, SYSCALL_INT80);
    assert_eq!(regs.rax, DONE_CALL);

    let syscall_entry = Registers {
        rip: SYSCALL_LOOP_ADDR,
        r12: CALL_COUNT,
        r13: ANSWER_RCX,
        r14: ANSWER_R11,
        ..regs
    };
    fault_answer(
        &port,
        done.ticket,
        FaultAction::Resume(Some(&syscall_entry)),
    )?;

    for remaining in (1..=CALL_COUNT).rev() {
        let report = receive_next(&port, &mut regs)?;
        assert_eq!(
            (
                report.event,
                report.class,
                report.cause,
                report.access,
                report.address,
                report.detail,
                report.flags,
            ),
            (
                EVENT_SYSCALL,
                0,
                0,
                0,
                0,
                SYSCALL_INSTRUCTION,
                PROCESS_FOREIGN
            )
        );
        assert_eq!(report.instruction, regs.rip);
        assert_eq!(regs.rcx, regs.rip);
        assert_eq!(regs.r11 & USER_FLAGS, regs.rflags & USER_FLAGS);
        assert_eq!(report.thread, start_report.thread);
        assert_eq!((regs.rax, regs.r12), (remaining, remaining));
        assert_eq!((regs.fs_base, regs.gs_base), (DATA_ADDR, DATA_ADDR + 8));

        regs.rax = remaining + 0x2000;
        regs.rcx = ANSWER_RCX;
        regs.r11 = ANSWER_R11;
        fault_answer(&port, report.ticket, FaultAction::Resume(Some(&regs)))?;
    }

    let done = receive_next(&port, &mut regs)?;
    assert_eq!(
        (done.event, done.detail, regs.rax),
        (EVENT_SYSCALL, SYSCALL_INSTRUCTION, SYSCALL_DONE_CALL)
    );
    let saved_child1 = regs;

    // A foreign process still refuses installs while running.
    let mut transfers = [MessageTransfer::Copy(&port_copy, Rights::WRITE)];
    assert_eq!(
        process_install(&child.process, &mut transfers, &mut installed),
        Err(AxiomError::Unsupported)
    );

    // Create and start a second thread in the running foreign process.
    let thread2 = thread_create_for(Some(&child.process), Some(Name::new("worker")?))?;
    thread_start_foreign(&thread2)?;
    let mut regs2 = Registers::default();
    let start2 = receive_next(&port, &mut regs2)?;
    assert_eq!((start2.event, start2.flags), (EVENT_START, PROCESS_FOREIGN));
    assert_eq!(start2.thread, thread2.info()?.label);

    let worker_user_flags = USER_FLAGS & !(1 << 8);
    let worker_regs = Registers {
        rip: WORKER_ADDR,
        rsp: STACK_TOP - 256,
        rflags: (!USER_FLAGS) | worker_user_flags,
        fs_base: 0,
        gs_base: 0,
        ..saved_child1
    };
    fault_answer(
        &port,
        start2.ticket,
        FaultAction::Resume(Some(&worker_regs)),
    )?;

    let worker_call = receive_next(&port, &mut regs2)?;
    assert_eq!(
        (worker_call.event, worker_call.detail),
        (EVENT_SYSCALL, SYSCALL_INT80)
    );
    assert_eq!(regs2.rax, WORKER_CALL);
    assert_eq!(regs2.rdx, worker_user_flags | INITIAL_FLAGS);
    assert_eq!(regs2.rflags & !USER_FLAGS, INITIAL_FLAGS);
    assert_eq!((regs2.fs_base, regs2.gs_base), (0, 0));

    // End thread 2 first; the process stays running until thread 1 also ends.
    fault_answer(&port, worker_call.ticket, FaultAction::EndThread)?;
    assert_eq!(
        thread_wait(&thread2, Deadline::NEVER)?,
        ThreadExit::Exited(0)
    );
    assert_eq!(process_exit_info(&child.process), Err(AxiomError::Busy));

    // End thread 1; the same hold ends the process with reason 1 and code 0.
    // A subsequent thread_create sees NotFound before thread 1 runs, and
    // process_end cannot replace Exited(0).
    fault_answer(&port, done.ticket, FaultAction::EndThread)?;
    assert_eq!(
        thread_create_for(Some(&child.process), None).err(),
        Some(AxiomError::NotFound)
    );
    process_end(&child.process)?;
    assert_eq!(
        thread_wait(&thread1, Deadline::NEVER)?,
        ThreadExit::Exited(0)
    );
    object_wait(
        child.process.as_handle()?,
        Conditions::SETTLED,
        Deadline::NEVER,
    )?;
    assert_eq!(process_exit_info(&child.process)?, ExitInfo::Exited(0));

    // Start a second child using the first child's registers, with every kernel
    // flag bit changed and zero segment bases.
    let child2 = process_create(&ProcessRequest {
        name: Name::new("foreign-child-2")?,
        ..request
    })?;
    map_object(
        (&child2.address_space, &code_obj),
        (0, PAGE_SIZE, CODE_ADDR),
        Permissions::READ_EXECUTE,
    )?;
    map_object(
        (&child2.address_space, &data_obj),
        (0, PAGE_SIZE, DATA_ADDR),
        Permissions::READ_WRITE,
    )?;
    let child2_thread = thread_create_for(Some(&child2.process), None)?;
    thread_start_foreign(&child2_thread)?;
    let start_c2 = receive_next(&port, &mut regs2)?;
    assert_eq!(start_c2.event, EVENT_START);
    let c2_regs = Registers {
        rip: WORKER_ADDR,
        rsp: STACK_TOP,
        rflags: (!USER_FLAGS) | (saved_child1.rflags & USER_FLAGS),
        fs_base: 0,
        gs_base: 0,
        ..saved_child1
    };
    fault_answer(&port, start_c2.ticket, FaultAction::Resume(Some(&c2_regs)))?;
    let c2_call = receive_next(&port, &mut regs2)?;
    assert_eq!(
        (c2_call.event, c2_call.detail, regs2.rax),
        (EVENT_SYSCALL, SYSCALL_INT80, WORKER_CALL)
    );
    assert_eq!(
        regs2.rdx,
        (saved_child1.rflags & USER_FLAGS) | INITIAL_FLAGS
    );
    fault_answer(&port, c2_call.ticket, FaultAction::EndThread)?;
    object_wait(
        child2.process.as_handle()?,
        Conditions::SETTLED,
        Deadline::NEVER,
    )?;
    assert_eq!(process_exit_info(&child2.process)?, ExitInfo::Exited(0));
    Ok(())
}

fn run_launcher_mode(start: &Start) -> Result<(), AxiomError> {
    let channel = OwnedHandle::adopt(start.handle(0).ok_or(AxiomError::InvalidHandle)?);
    let port = fault_port_create()?;
    let mut port_write = port.duplicate(Rights::WRITE | Rights::TRANSFER)?;
    channel_send(
        &channel,
        b"port",
        &mut [MessageTransfer::Move(&mut port_write, Rights::WRITE)],
    )?;

    object_wait(channel.as_handle()?, Conditions::READABLE, Deadline::NEVER)?;
    let mut bytes = [0u8; 16];
    let mut handles: [Option<Received>; 2] = [None, None];
    let received = channel_receive(&channel, &mut bytes, &mut handles)?;
    assert_eq!(received.handles, 2);
    let [Some(proc_recv), Some(space_recv)] = handles else {
        return Err(AxiomError::InvalidHandle);
    };
    let child_process = proc_recv.handle;
    let child_space = AddressSpace::from_owned(space_recv.handle)?;

    let code_obj = prepare_code_object()?;
    let data_obj = prepare_data_object()?;
    map_object(
        (&child_space, &code_obj),
        (0, PAGE_SIZE, CODE_ADDR),
        Permissions::READ_EXECUTE,
    )?;
    map_object(
        (&child_space, &data_obj),
        (0, PAGE_SIZE, DATA_ADDR),
        Permissions::READ_WRITE,
    )?;

    let mut regs = Registers::default();
    let report = receive_next(&port, &mut regs)?;
    assert_eq!((report.event, report.flags), (EVENT_START, PROCESS_FOREIGN));
    assert_eq!(report.process, child_process.info()?.label);

    let start_regs = Registers {
        rip: WORKER_ADDR,
        rsp: STACK_TOP,
        rflags: INITIAL_FLAGS,
        ..Registers::default()
    };
    fault_answer(&port, report.ticket, FaultAction::Resume(Some(&start_regs)))?;

    let call = receive_next(&port, &mut regs)?;
    assert_eq!(
        (call.event, call.detail, regs.rax),
        (EVENT_SYSCALL, SYSCALL_INT80, WORKER_CALL)
    );
    fault_answer(&port, call.ticket, FaultAction::EndThread)?;

    object_wait(
        child_process.as_handle()?,
        Conditions::SETTLED,
        Deadline::NEVER,
    )?;
    assert_eq!(process_exit_info(&child_process)?, ExitInfo::Exited(0));
    Ok(())
}

fn receive_next(
    port: &OwnedHandle,
    registers: &mut Registers,
) -> Result<user_runtime::abi::fault::FaultReport, AxiomError> {
    object_wait(port.as_handle()?, Conditions::READABLE, Deadline::NEVER)?;
    fault_receive(port, Some(registers))
}

fn prepare_code_object() -> Result<OwnedHandle, AxiomError> {
    let own = AddressSpace::own()?;
    let obj = OwnedHandle::adopt(memory::create(
        PAGE_SIZE,
        Rights::READ | Rights::WRITE | Rights::EXECUTE,
    )?);
    let temp = map_anywhere((&own, &obj), PAGE_SIZE, Permissions::READ_WRITE)?;
    let base = usize::try_from(temp).map_err(|_| AxiomError::InvalidArgument)?;
    let syscall_off =
        usize::try_from(SYSCALL_LOOP_OFFSET).map_err(|_| AxiomError::InvalidArgument)?;
    let worker_off = usize::try_from(WORKER_OFFSET).map_err(|_| AxiomError::InvalidArgument)?;
    // SAFETY: `temp` is a freshly mapped writable page owned solely by this thread.
    unsafe {
        core::ptr::copy_nonoverlapping(
            MAIN_CODE.as_ptr(),
            core::ptr::with_exposed_provenance_mut::<u8>(base),
            MAIN_CODE.len(),
        );
    }
    // SAFETY: `base + syscall_off` lies inside the same freshly mapped page.
    unsafe {
        core::ptr::copy_nonoverlapping(
            SYSCALL_LOOP_CODE.as_ptr(),
            core::ptr::with_exposed_provenance_mut::<u8>(base + syscall_off),
            SYSCALL_LOOP_CODE.len(),
        );
    }
    // SAFETY: `base + worker_off` lies inside the same freshly mapped page.
    unsafe {
        core::ptr::copy_nonoverlapping(
            WORKER_CODE.as_ptr(),
            core::ptr::with_exposed_provenance_mut::<u8>(base + worker_off),
            WORKER_CODE.len(),
        );
    }
    // SAFETY: `temp` is no longer referenced by this thread.
    unsafe { own.unmap(temp, PAGE_SIZE, Afterward::Free) }?;
    Ok(obj)
}

fn prepare_data_object() -> Result<OwnedHandle, AxiomError> {
    let own = AddressSpace::own()?;
    let obj = OwnedHandle::adopt(memory::create(2 * PAGE_SIZE, Rights::READ | Rights::WRITE)?);
    let temp = map_anywhere((&own, &obj), PAGE_SIZE, Permissions::READ_WRITE)?;
    let base = usize::try_from(temp).map_err(|_| AxiomError::InvalidArgument)?;
    // SAFETY: `temp` is a freshly mapped writable page owned solely by this thread.
    unsafe { core::ptr::with_exposed_provenance_mut::<u64>(base).write(FS_WORD) };
    // SAFETY: the second aligned word lies inside the same freshly mapped page.
    unsafe { core::ptr::with_exposed_provenance_mut::<u64>(base + 8).write(GS_WORD) };
    // SAFETY: `temp` is no longer referenced by this thread.
    unsafe { own.unmap(temp, PAGE_SIZE, Afterward::Free) }?;
    Ok(obj)
}

fn map_anywhere(
    (space, object): (&AddressSpace, &OwnedHandle),
    length: u64,
    permissions: Permissions,
) -> Result<u64, AxiomError> {
    let request = MapRequest {
        object: u64::from(object.as_handle()?.to_raw()),
        offset: 0,
        length,
        address: 0,
        permissions: permissions.bits(),
        maximum: permissions.bits(),
        flags: 0,
        reserved: 0,
    };
    space.map(&request)
}

fn map_object(
    (space, object): (&AddressSpace, &OwnedHandle),
    (offset, length, address): (u64, u64, u64),
    permissions: Permissions,
) -> Result<(), AxiomError> {
    let request = MapRequest {
        object: u64::from(object.as_handle()?.to_raw()),
        offset,
        length,
        address,
        permissions: permissions.bits(),
        maximum: permissions.bits(),
        flags: 0,
        reserved: 0,
    };
    space.map(&request)?;
    Ok(())
}

fn map_in_reserved(
    (space, object): (&AddressSpace, &OwnedHandle),
    (offset, length, address): (u64, u64, u64),
    permissions: Permissions,
) -> Result<(), AxiomError> {
    let request = MapRequest {
        object: u64::from(object.as_handle()?.to_raw()),
        offset,
        length,
        address,
        permissions: permissions.bits(),
        maximum: permissions.bits(),
        flags: 0,
        reserved: 0,
    };
    // SAFETY: the caller reserved this range in the foreign child's space.
    unsafe { space.map_in_reserved(&request) }?;
    Ok(())
}
