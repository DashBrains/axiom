//! Launches the owned Linux test program on a fault port from the service.

#![no_std]
#![no_main]
#![deny(clippy::indexing_slicing, clippy::string_slice)]
#![expect(
    unsafe_code,
    reason = "initializes a private stack through a temporary local alias"
)]

extern crate alloc;

use alloc::string::String;
use alloc::vec::Vec;
use core::time::Duration;
use elf_check::LinuxImage;
use linux_core::lifecycle::{ProcessLabel, ThreadLabel};
use linux_core::start::{StackInput, StartPlan, plan_start};
use linux_server::probe_fixture::{STACK, check_image, read_program, recipe};
use linux_server::{ACCEPTED, Handoff, PORT_OFFER, REJECTED, receive};
use user_runtime::abi::conditions::Conditions;
use user_runtime::abi::memory::{MapRequest, Permissions};
use user_runtime::abi::process::{ExitInfo, Name, ProcessRequest};
use user_runtime::abi::version::Version;
use user_runtime::abi::{AxiomError, ObjectKind, Rights};
use user_runtime::memory::{self, AddressSpace, Afterward};
use user_runtime::{
    CreatedProcess, Deadline, MessageTransfer, OwnedHandle, Start, channel_send, object_wait,
    process_create, process_end, process_exit_info, random, thread_create_for,
    thread_start_foreign,
};

user_runtime::main!(run);

fn run(start: &Start) -> u64 {
    match launch(start) {
        Ok(()) => 0,
        Err(error) => u64::from(error.code()),
    }
}

fn launch(start: &Start) -> Result<(), AxiomError> {
    let channel = OwnedHandle::adopt(start.handle(0).ok_or(AxiomError::InvalidHandle)?);
    let root = OwnedHandle::adopt(start.handle(1).ok_or(AxiomError::InvalidHandle)?);
    let mode = start.arg_bytes();
    let deadline = Deadline::after(Duration::from_secs(10));
    let mut offer = [0; 3];
    let mut received = [None];
    let message = receive(&channel, (&mut offer, &mut received), deadline)?;
    let [Some(port)] = received else {
        return Err(AxiomError::InvalidHandle);
    };
    if message.bytes != PORT_OFFER.len()
        || offer != PORT_OFFER
        || port.kind() != Some(ObjectKind::FaultPort)
        || port.rights() != Some(Rights::WRITE)
    {
        return Err(AxiomError::InvalidArgument);
    }
    let port = port.handle;

    let bytes = read_program(&root)?;
    drop(root);
    let image = check_image(&bytes)?;
    let plan = plan_stack(&image)?;

    let guest = process_create(&ProcessRequest {
        job: 0,
        fault_port: u64::from(port.as_handle()?.to_raw()),
        version: Version::new(0, 0),
        flags: 0,
        name: Name::new("write-exit")?,
    })?;
    drop(port);
    let result = prepare(&guest, &plan).and_then(|handoff| {
        offer_guest(
            &channel,
            (handoff, &guest.process, guest.address_space),
            (deadline, mode),
        )
    });
    if result.is_err() {
        process_end(&guest.process)?;
        object_wait(
            guest.process.as_handle()?,
            Conditions::SETTLED,
            Deadline::NEVER,
        )?;
    }
    result
}

fn plan_stack<'image, 'file>(
    image: &'image LinuxImage<'file>,
) -> Result<StartPlan<'image, 'file>, AxiomError> {
    let recipe = recipe().map_err(|_| AxiomError::InvalidImage)?;
    let case = recipe
        .cases
        .iter()
        .find(|case| case.id == "write-exit")
        .ok_or(AxiomError::InvalidImage)?;
    let mut argv = Vec::new();
    argv.try_reserve_exact(case.args.len() + 1)
        .map_err(|_| AxiomError::OutOfMemory)?;
    argv.push(recipe.executable.as_bytes());
    argv.extend(case.args.iter().map(|argument| argument.as_bytes()));

    let mut environment = Vec::new();
    environment
        .try_reserve_exact(recipe.env.len())
        .map_err(|_| AxiomError::OutOfMemory)?;
    for variable in &recipe.env {
        let mut encoded = String::new();
        encoded
            .try_reserve_exact(variable.key.len() + 1 + variable.value.len())
            .map_err(|_| AxiomError::OutOfMemory)?;
        encoded.push_str(&variable.key);
        encoded.push('=');
        encoded.push_str(&variable.value);
        environment.push(encoded);
    }
    let envp: Vec<_> = environment
        .iter()
        .map(|variable| variable.as_bytes())
        .collect();

    let mut entropy = [0; 16];
    random(&mut entropy)?;
    plan_start(
        image,
        STACK,
        &StackInput {
            argv: &argv,
            envp: &envp,
            execfn: recipe.executable.as_bytes(),
            random: entropy,
        },
    )
    .map_err(|_| AxiomError::InvalidImage)
}

fn prepare(guest: &CreatedProcess, plan: &StartPlan<'_, '_>) -> Result<Handoff, AxiomError> {
    let space = &guest.address_space;
    let process = &guest.process;
    let image = plan.image();
    let window = image.window();
    let bounds = space.info()?;
    if window.start < bounds.lowest || window.end > bounds.end {
        return Err(AxiomError::InvalidImage);
    }

    process_builder::materialize_linux(space, image).map_err(|error| match error {
        process_builder::Error::Kernel(error) => error,
        process_builder::Error::Image(_)
        | process_builder::Error::LegacyImage
        | process_builder::Error::Record(_) => AxiomError::InvalidImage,
    })?;
    map_stack(space, plan)?;
    let thread = thread_create_for(Some(process), Some(Name::new("init")?))?;
    let handoff = Handoff {
        process: ProcessLabel::new(process.info()?.label).ok_or(AxiomError::InvalidArgument)?,
        thread: ThreadLabel::new(thread.info()?.label).ok_or(AxiomError::InvalidArgument)?,
        entry: image.entry(),
        stack: plan.rsp(),
    };
    thread_start_foreign(&thread)?;
    drop(thread);
    Ok(handoff)
}

fn offer_guest(
    channel: &OwnedHandle,
    (mut handoff, process, space): (Handoff, &OwnedHandle, AddressSpace),
    (deadline, mode): (Deadline, &[u8]),
) -> Result<(), AxiomError> {
    match mode {
        b"before-handoff" => user_runtime::exit(41),
        b"deadline" => {
            let result = receive(channel, (&mut [0], &mut []), deadline);
            if result == Err(AxiomError::PeerClosed) {
                return Ok(());
            }
            return Err(AxiomError::InvalidArgument);
        }
        b"wrong-label" => {
            handoff.thread = ThreadLabel::new(handoff.thread.raw() ^ (1 << 63))
                .ok_or(AxiomError::InvalidArgument)?;
        }
        b"reject-handoff" => handoff.stack -= 1,
        _ => {}
    }

    let mut space = space.into_owned();
    channel_send(
        channel,
        &handoff.encode(),
        &mut [
            MessageTransfer::Copy(process, Rights::READ | Rights::ADMIN),
            MessageTransfer::Move(&mut space, Rights::READ | Rights::WRITE),
        ],
    )?;
    if mode == b"during-handoff" {
        user_runtime::exit(42);
    }
    let mut answer = [0; 3];
    let message = receive(channel, (&mut answer, &mut []), deadline)?;
    if mode == b"reject-handoff" && message.bytes == REJECTED.len() && answer == REJECTED {
        return Err(AxiomError::AccessDenied);
    }
    if message.bytes != ACCEPTED.len() || answer != ACCEPTED {
        return Err(AxiomError::AccessDenied);
    }
    match mode {
        b"after-handoff" => user_runtime::exit(43),
        b"service-death" => {
            object_wait(process.as_handle()?, Conditions::SETTLED, deadline)?;
            if process_exit_info(process)? != ExitInfo::FaultPortClosed {
                return Err(AxiomError::InvalidArgument);
            }
        }
        b"external-end" => end_on_request(channel, process, deadline)?,
        _ => {}
    }
    Ok(())
}

fn end_on_request(
    channel: &OwnedHandle,
    process: &OwnedHandle,
    deadline: Deadline,
) -> Result<(), AxiomError> {
    let mut request = [0; 3];
    let message = receive(channel, (&mut request, &mut []), deadline)?;
    if message.bytes != request.len() || request != *b"end" {
        return Err(AxiomError::InvalidArgument);
    }

    process_end(process)?;
    object_wait(process.as_handle()?, Conditions::SETTLED, deadline)?;
    if process_exit_info(process)? != ExitInfo::Ended {
        return Err(AxiomError::InvalidArgument);
    }
    channel_send(channel, b"end", &mut [])
}

fn map_stack(space: &AddressSpace, plan: &StartPlan<'_, '_>) -> Result<(), AxiomError> {
    let (stack, permissions) = plan.stack();
    let guard = plan.guard();
    space.reserve(guard.start, guard.end - guard.start)?;
    let length = stack.end - stack.start;
    let object = OwnedHandle::adopt(memory::create(length, Rights::READ | Rights::WRITE)?);
    let request = MapRequest {
        object: u64::from(object.as_handle()?.to_raw()),
        length,
        permissions: permissions.bits(),
        maximum: Permissions::READ_WRITE.bits(),
        ..MapRequest::default()
    };
    let local = AddressSpace::own()?;
    let alias = local.map(&request)?;
    let offset = plan.rsp() - stack.start;
    // SAFETY: the plan bounds its bytes in the stack, and only this thread
    // can reach the fresh temporary alias before the final guest mapping.
    unsafe {
        core::ptr::copy_nonoverlapping(
            plan.bytes().as_ptr(),
            (alias + offset) as *mut u8,
            plan.bytes().len(),
        );
    }
    // SAFETY: the raw pointer above was used only to copy the bytes.
    unsafe { local.unmap(alias, length, Afterward::Free) }?;
    space.map(&MapRequest {
        address: stack.start,
        ..request
    })?;
    Ok(())
}
