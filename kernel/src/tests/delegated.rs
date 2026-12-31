//! Fixtures for the process-control calls. All calls here go through ring 3.

#![expect(clippy::expect_used, reason = "a QEMU test case fails by panicking")]

use abi::channel::HandleTransfer;
use abi::memory::Permissions;
use abi::process::{ExitInfo, Name, ProcessCreated, ProcessRequest, STACK_TOP};
use abi::{AxiomError, Handle, syscall, user, version};
use object_arena::ObjectId;

use crate::arch::testing::programs::Program;
use crate::arch::user::ThreadStart;
use crate::objects::{self, address_space};
use crate::process::{self, usermode};
use crate::tests::proxy::{PATH_A, PATH_B, Proxy, raw, start_of};

pub(super) const REQUEST: ProcessRequest = ProcessRequest {
    job: 0,
    fault_port: 0,
    version: version::CURRENT,
    flags: 0,
    name: Name::EMPTY,
};

pub(super) fn create(p: &mut Proxy, request: ProcessRequest) -> Result<ProcessCreated, AxiomError> {
    p.write(PATH_A, &request.encode());
    p.call(syscall::PROCESS_CREATE, [PATH_A, PATH_B, 0, 0, 0])?;
    let mut bytes = [0; ProcessCreated::SIZE];
    p.read(PATH_B, &mut bytes);
    Ok(ProcessCreated::decode(&bytes).expect("a process creation result"))
}

pub(super) fn end(p: &mut Proxy, child: Handle) -> Result<u64, AxiomError> {
    p.call(syscall::PROCESS_END, [raw(child), 0, 0, 0, 0])
}

pub(super) fn install_args(p: &mut Proxy, child: Handle, transfers: &[HandleTransfer]) -> [u64; 5] {
    for (index, transfer) in transfers.iter().enumerate() {
        p.write(
            PATH_A + (index * HandleTransfer::SIZE) as u64,
            &transfer.encode(),
        );
    }
    [raw(child), PATH_A, transfers.len() as u64, PATH_B, 0]
}

pub(super) fn exit_info(p: &mut Proxy, child: Handle) -> Result<ExitInfo, AxiomError> {
    p.call(syscall::PROCESS_EXIT_INFO, [raw(child), PATH_B, 0, 0, 0])?;
    let mut bytes = [0; ExitInfo::SIZE];
    p.read(PATH_B, &mut bytes);
    Ok(ExitInfo::decode(&bytes).expect("a process exit record"))
}

pub(super) fn behind(p: &Proxy, handle: Handle) -> ObjectId {
    let id = process::object_id(p.process()).expect("the creator");
    objects::with_objects(|arena, _| {
        process::with_handles_taken(arena, id, |_, handles| handles.resolve(handle))
            .expect("a live handle")
            .2
    })
}

pub(super) fn thread_create(
    p: &mut Proxy,
    target: Handle,
    name_pointer: u64,
) -> Result<Handle, AxiomError> {
    p.call(syscall::THREAD_CREATE, [raw(target), 0, name_pointer, 0, 0])
        .map(|raw| Handle::from_raw(u32::try_from(raw).expect("a thread handle")))
}

pub(super) fn thread_start(
    p: &mut Proxy,
    thread: Handle,
    start: ThreadStart,
) -> Result<u64, AxiomError> {
    p.write(PATH_A, &start.encode());
    p.call(syscall::THREAD_START, [raw(thread), PATH_A, 0, 0, 0])
}

/// Fills the child for lifecycle checks. The runtime fixture exercises the
/// corresponding user mappings through the public calls.
pub(super) fn prepare(
    p: &Proxy,
    child: ProcessCreated,
    (program, args): (Program, [u64; 2]),
) -> ThreadStart {
    let space = behind(p, child.address_space);
    usermode::map_embedded(space).expect("the code");
    let stack = crate::memory::Pages::new(1).expect("a stack page");
    address_space::map_new_object(
        space,
        STACK_TOP - user::PAGE_SIZE,
        Permissions::READ_WRITE,
        stack,
    )
    .expect("the stack");
    ThreadStart {
        stack: STACK_TOP,
        ..start_of(program, args)
    }
}
