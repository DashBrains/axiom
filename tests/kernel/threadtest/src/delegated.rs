//! Build a program using the public process, address space, and thread calls.

use core::ptr;

use user_runtime::abi::arch::x86_64::ThreadStart;
use user_runtime::abi::memory::{MapRequest, Permissions};
use user_runtime::abi::process::{
    ExitInfo, ExitStatus, Name, ProcessRequest, STACK_PAGES, STACK_TOP,
};
use user_runtime::abi::{AxiomError, Rights, syscall, user, version};
use user_runtime::memory::{self, AddressSpace, Afterward};
use user_runtime::{
    OwnedHandle, process_create, process_exit_info, thread_create_for, thread_start, wait,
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
        args: [72, 0],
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

    // mov eax, EXIT; int 0x80; ud2. The exit code is already in rdi.
    let [a, b, c, d, ..] = syscall::EXIT.to_le_bytes();
    let bytes = [0xb8, a, b, c, d, 0xcd, 0x80, 0x0f, 0x0b];
    // SAFETY: this is a new writable page that only this thread uses. The
    // bytes fit in it, and no reference to the page remains after the copy.
    unsafe { ptr::copy_nonoverlapping(bytes.as_ptr(), local as *mut u8, bytes.len()) };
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
