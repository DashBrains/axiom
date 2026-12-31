//! Grows a ring-3 stack through faults answered by a thread of the same process.

#![no_std]
#![no_main]
#![expect(
    unsafe_code,
    reason = "the test thread has its own assembly entry and stack"
)]

use core::arch::naked_asm;
use user_runtime::abi::arch::x86_64::{Registers, ThreadStart};
use user_runtime::abi::conditions::Conditions;
use user_runtime::abi::fault::{ADDRESS_VALID, EVENT_FAULT};
use user_runtime::abi::memory::{MapRequest, Permissions};
use user_runtime::abi::process::Name;
use user_runtime::abi::thread::ThreadExit;
use user_runtime::abi::user::PAGE_SIZE;
use user_runtime::abi::{AxiomError, Rights, syscall};
use user_runtime::memory::{self, AddressSpace};
use user_runtime::{
    Deadline, FaultAction, OwnedHandle, Start, fault_answer, fault_bind, fault_port_create,
    fault_receive, object_wait, thread_create_for, thread_start, thread_wait,
};

const PAGES: u64 = 16;
const VECTOR: u64 = 0x5a77_ef10_6843_1234;
const FS_WORD: u64 = 0x1357;
const GS_WORD: u64 = 0x2468;
const FLAGS: u64 = 0x40ed7;

user_runtime::main!(run);

fn run(_: &Start) -> u64 {
    match grow_stack() {
        Ok(()) => 0,
        Err(error) => u64::from(error.code()),
    }
}

fn grow_stack() -> Result<(), AxiomError> {
    let space = AddressSpace::own()?;
    let length = (PAGES + 1) * PAGE_SIZE;
    let region = space.reserve(0, length)?;
    let memory = OwnedHandle::adopt(memory::create(length, Rights::READ | Rights::WRITE)?);
    let top = region + PAGES * PAGE_SIZE;
    map_page(&space, &memory, (region, top))?;
    let base = usize::try_from(top).map_err(|_| AxiomError::InvalidArgument)?;
    // SAFETY: these two aligned words are in the mapping just made and the new
    // thread has not started.
    unsafe { core::ptr::with_exposed_provenance_mut::<u64>(base).write(FS_WORD) };
    // SAFETY: the second aligned word is in the same owned mapping.
    unsafe { core::ptr::with_exposed_provenance_mut::<u64>(base + 8).write(GS_WORD) };

    let port = fault_port_create()?;
    fault_bind(None, Some(&port))?;
    let thread = thread_create_for(None, Some(Name::new("recoverable")?))?;
    let start = ThreadStart {
        entry: grow as *const () as u64,
        stack: top + 16,
        args: [VECTOR, 0],
        ..ThreadStart::default()
    };
    // SAFETY: grow is a naked entry that exits without returning and uses
    // only the stack reserved above, with the first page already mapped.
    unsafe { thread_start(&thread, &start) }?;

    let mut registers = Registers::default();
    object_wait(port.as_handle()?, Conditions::READABLE, Deadline::NEVER)?;
    let first = fault_receive(&port, Some(&mut registers))?;
    assert_eq!(
        (first.event, first.class, first.detail),
        (EVENT_FAULT, 6, 3)
    );
    assert_eq!(first.thread, thread.info()?.label);

    let mut expected = Registers {
        rax: 1,
        rbx: 2,
        rcx: PAGES,
        rdx: 4,
        rsi: 5,
        rdi: 6,
        rbp: 7,
        rsp: top + 16,
        r8: 8,
        r9: 9,
        r10: 10,
        r11: 11,
        r12: 12,
        r13: 13,
        r14: 14,
        r15: 15,
        rip: registers.rip,
        rflags: FLAGS,
        fs_base: top,
        gs_base: top + 8,
    };
    let with_kernel_bits = Registers {
        rflags: FLAGS | !0x24_0dd5,
        ..expected
    };
    fault_answer(
        &port,
        first.ticket,
        FaultAction::Resume(Some(&with_kernel_bits)),
    )?;

    let mut fault_ip = None;
    for page in (0..PAGES).rev() {
        object_wait(port.as_handle()?, Conditions::READABLE, Deadline::NEVER)?;
        let fault = fault_receive(&port, Some(&mut registers))?;
        let address = region + page * PAGE_SIZE;
        expected.rsp = address + 16;
        expected.rcx = page + 1;
        expected.rip = *fault_ip.get_or_insert(fault.instruction);

        assert_eq!((fault.event, fault.class, fault.cause), (EVENT_FAULT, 1, 1));
        assert_eq!(
            (fault.address, fault.access, fault.flags),
            (expected.rsp, 2, ADDRESS_VALID)
        );
        assert_eq!(fault.detail, 14 | (6 << 32));
        assert_eq!(fault.thread, first.thread);
        assert_eq!(registers, expected);

        map_page(&space, &memory, (region, address))?;
        fault_answer(&port, fault.ticket, FaultAction::Resume(None))?;
    }

    fault_bind(None, None)?;
    assert_eq!(
        thread_wait(&thread, Deadline::NEVER)?,
        ThreadExit::Exited(0)
    );
    for page in 0..PAGES {
        let address = usize::try_from(region + page * PAGE_SIZE + 16)
            .map_err(|_| AxiomError::InvalidArgument)?;
        // SAFETY: all the stack pages are now mapped and the only writing
        // thread has stopped. This word is aligned and wholly in its page.
        let written = unsafe { core::ptr::with_exposed_provenance::<u64>(address).read() };
        assert_eq!(written, 1, "resumed at the store");
    }
    Ok(())
}

fn map_page(
    space: &AddressSpace,
    memory: &OwnedHandle,
    (base, page): (u64, u64),
) -> Result<(), AxiomError> {
    let permissions = Permissions::READ_WRITE.bits();
    let request = MapRequest {
        object: u64::from(memory.as_handle()?.to_raw()),
        offset: page - base,
        length: PAGE_SIZE,
        address: page,
        permissions,
        maximum: permissions,
        flags: 0,
        reserved: 0,
    };
    // SAFETY: the entire reservation was made by this test for this stack.
    unsafe { space.map_in_reserved(&request) }?;
    Ok(())
}

#[unsafe(naked)]
extern "C" fn grow() -> ! {
    naked_asm!(
        "movq xmm0, rdi",
        "int3",
        "2:",
        "lea rsp, [rsp - 4096]",
        "mov [rsp], rax",
        "loop 2b",
        "movq rdi, xmm0",
        "movabs rdx, {vector}",
        "cmp rdi, rdx",
        "jne 3f",
        "cmp qword ptr fs:[0], {fs_word}",
        "jne 3f",
        "cmp qword ptr gs:[0], {gs_word}",
        "jne 3f",
        "xor edi, edi",
        "jmp 4f",
        "3:",
        "mov edi, 1",
        "4:",
        "mov eax, {exit}",
        "int 0x80",
        "ud2",
        vector = const VECTOR,
        fs_word = const FS_WORD,
        gs_word = const GS_WORD,
        exit = const syscall::THREAD_EXIT,
    )
}
