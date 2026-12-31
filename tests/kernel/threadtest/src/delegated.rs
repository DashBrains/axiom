//! Build a program using the public process, address space, and thread calls.

use core::arch::global_asm;
use core::ptr;

use user_runtime::abi::arch::x86_64::ThreadStart;
use user_runtime::abi::memory::{MapRequest, Permissions};
use user_runtime::abi::process::{
    ExitInfo, ExitStatus, Name, ProcessRequest, STACK_PAGES, STACK_TOP,
};
use user_runtime::abi::{AxiomError, Rights, syscall, user, version};
use user_runtime::memory::{self, AddressSpace, Afterward};
use user_runtime::{
    MessageTransfer, OwnedHandle, channel_create, channel_receive, channel_send, process_create,
    process_exit_info, process_install, thread_create_for, thread_start, wait,
};

use super::jobs::{Outcome, expect, step};

pub(super) fn round_trip() -> Outcome {
    let child = step(
        "create a process",
        process_create(&ProcessRequest {
            job: 0,
            fault_port: 0,
            version: version::CURRENT,
            flags: 0,
            name: step("process name", Name::new("shared.child"))?,
        }),
    )?;
    expect("no entry library", child.entry_library, 0)?;
    expect(
        "the child is created",
        process_exit_info(&child.process),
        Err(AxiomError::Busy),
    )?;

    let (parent, mut reader) = step("create the control channel", channel_create(1, 0))?;
    step(
        "queue a byte before install",
        channel_send(&parent, b"q", &mut []),
    )?;
    let mut installed = [0; 2];
    step(
        "install the control end and copy a writer",
        process_install(
            &child.process,
            &mut [
                MessageTransfer::Move(&mut reader, Rights::READ | Rights::WRITE),
                MessageTransfer::Copy(&parent, Rights::WRITE),
            ],
            &mut installed,
        ),
    )?;
    expect(
        "the moved owner is empty",
        reader.as_handle(),
        Err(AxiomError::InvalidHandle),
    )?;

    let entry = code(&child.address_space)?;
    let length = STACK_PAGES * user::PAGE_SIZE;
    let stack = step(
        "make the stack",
        memory::create(length, Rights::READ | Rights::WRITE),
    )
    .map(OwnedHandle::adopt)?;
    let request = MapRequest {
        object: u64::from(step("stack handle", stack.as_handle())?.to_raw()),
        address: STACK_TOP - length,
        length,
        permissions: Permissions::READ_WRITE.bits(),
        maximum: Permissions::READ_WRITE.bits(),
        offset: 0,
        flags: 0,
        reserved: 0,
    };
    step("map the stack", child.address_space.map(&request))?;
    let thread = step(
        "create the first thread",
        thread_create_for(
            Some(&child.process),
            Some(step("thread name", Name::new("entry"))?),
        ),
    )?;
    let start = ThreadStart {
        entry,
        stack: STACK_TOP,
        args: installed,
        ..ThreadStart::default()
    };
    // SAFETY: the code exits and never returns. It has its own mapped stack,
    // which the child keeps until it stops, and it needs no TLS.
    step("start the child", unsafe { thread_start(&thread, &start) })?;
    drop(child.address_space);

    let handle = step("child handle", child.process.as_handle())?;
    expect(
        "legacy wait reads the exit",
        wait(handle),
        Ok(ExitStatus::Exited(72)),
    )?;
    let mut response = [0];
    let received = step(
        "read the child's answer",
        channel_receive(&parent, &mut response, &mut []),
    )?;
    expect(
        "the child echoed the queued byte",
        (received.bytes, response),
        (1, *b"q"),
    )?;
    expect(
        "exit info reads the same code",
        process_exit_info(&child.process),
        Ok(ExitInfo::Exited(72)),
    )
}

fn code(target: &AddressSpace) -> Result<u64, alloc::string::String> {
    let rights = Rights::READ | Rights::WRITE | Rights::EXECUTE;
    let object = step(
        "create code memory",
        memory::create(user::PAGE_SIZE, rights),
    )
    .map(OwnedHandle::adopt)?;
    let source = step("own address space", AddressSpace::own())?;
    let request = MapRequest {
        object: u64::from(step("code handle", object.as_handle())?.to_raw()),
        address: 0,
        length: user::PAGE_SIZE,
        permissions: Permissions::READ_WRITE.bits(),
        maximum: Permissions::READ_WRITE.bits(),
        offset: 0,
        flags: 0,
        reserved: 0,
    };
    let local = step("map writable code here", source.map(&request))?;

    let first = (&raw const delegated_entry).cast::<u8>();
    let length = (&raw const delegated_entry_end).addr() - first.addr();
    assert!(u64::try_from(length).is_ok_and(|length| length <= user::PAGE_SIZE));
    // SAFETY: The symbols delimit one initialized assembly routine. The
    // destination is a separate, writable page that only this thread uses.
    unsafe { ptr::copy_nonoverlapping(first, local as *mut u8, length) };
    // SAFETY: the page no longer has a user, and the child's map comes next.
    step("unmap writable code", unsafe {
        source.unmap(local, user::PAGE_SIZE, Afterward::Free)
    })?;

    step(
        "map executable code in the child",
        target.map(&MapRequest {
            permissions: Permissions::READ_EXECUTE.bits(),
            maximum: Permissions::READ_EXECUTE.bits(),
            ..request
        }),
    )
}

unsafe extern "C" {
    static delegated_entry: u8;
    static delegated_entry_end: u8;
}

// Position-independent child. Its first argument is the installed reader,
// which also writes back to the parent. The move must preserve its queue.
global_asm!(
    ".pushsection .rodata.delegated_entry, \"a\"",
    ".global delegated_entry, delegated_entry_end",
    "delegated_entry:",
    "sub rsp, 48",
    "lea rsi, [rsp + 32]",
    "mov edx, 1",
    "xor r10d, r10d",
    "xor r8d, r8d",
    "mov r9, rsp",
    "mov eax, {receive}",
    "int 0x80",
    "test rax, rax",
    "jnz 2f",
    "cmp dword ptr [rsp], 1",
    "jne 2f",
    "mov edx, 1",
    "mov eax, {send}",
    "int 0x80",
    "test rax, rax",
    "jnz 2f",
    "mov edi, 72",
    "jmp 3f",
    "2:",
    "mov edi, 73",
    "3:",
    "mov eax, {exit}",
    "int 0x80",
    "ud2",
    "delegated_entry_end:",
    ".popsection",
    receive = const syscall::CHANNEL_RECEIVE,
    send = const syscall::CHANNEL_SEND,
    exit = const syscall::EXIT,
);
