//! Launches a Linux fixture on a fault port from the test service.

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
use linux_probe_fixture::{
    FAULT_PROBE_ENTRY, Fixture, FixtureRecipe, REPEATS, STACK, check_image_at,
    read_performance_probe, read_program, read_register_probe, read_stop_probe, recipe,
};
use linux_server::{ACCEPTED, Handoff, PORT_OFFER, REJECTED, receive};
use user_runtime::abi::conditions::Conditions;
use user_runtime::abi::memory::{MapRequest, Permissions};
use user_runtime::abi::process::{ExitInfo, Name, ProcessRequest};
use user_runtime::abi::version::{CURRENT, Version};
use user_runtime::abi::{AxiomError, Handle, ObjectKind, Rights};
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
    let sync = OwnedHandle::adopt(start.handle(2).ok_or(AxiomError::InvalidHandle)?);
    let supervisor = start.handle(3).map(OwnedHandle::adopt);
    let (bytes, recipe, case, bias) = if let Some(fixture) = Fixture::for_mode(mode) {
        (
            fixture.read_program(&root)?,
            fixture.recipe(&root)?,
            fixture.case,
            fixture.bias,
        )
    } else {
        let bytes = match mode {
            b"fs-base" => read_register_probe(&root)?,
            b"performance-uid" => read_performance_probe(&root)?,
            mode if mode.starts_with(b"stop-") => read_stop_probe(&root)?,
            _ => read_program(&root)?,
        };
        (
            bytes,
            recipe().map_err(|_| AxiomError::InvalidImage)?,
            "write-exit",
            0,
        )
    };
    drop(root);
    let image = check_image_at(&bytes, bias)?;
    let run = LaunchRun {
        mode,
        case,
        recipe: &recipe,
        sync: &sync,
        supervisor: supervisor.as_ref(),
    };
    if mode != b"repeat" {
        return launch_guest(channel, &image, &run);
    }

    for _ in 0..REPEATS {
        let mut command = [0; 3];
        let mut handles = [None];
        let message = receive(&channel, (&mut command, &mut handles), Deadline::NEVER)?;
        let [Some(next)] = handles else {
            return Err(AxiomError::InvalidArgument);
        };
        if command != *b"run" || message.bytes != command.len() {
            return Err(AxiomError::InvalidArgument);
        }
        launch_guest(next.handle, &image, &run)?;
    }
    // Remain parked for the supervisor's final in-process resource sample.
    match receive(&channel, (&mut [0], &mut []), Deadline::NEVER) {
        Err(AxiomError::PeerClosed) => Ok(()),
        _ => Err(AxiomError::InvalidArgument),
    }
}

struct LaunchRun<'a> {
    mode: &'a [u8],
    case: &'a str,
    recipe: &'a FixtureRecipe,
    sync: &'a OwnedHandle,
    supervisor: Option<&'a OwnedHandle>,
}

fn launch_guest(
    channel: OwnedHandle,
    image: &LinuxImage<'_>,
    run: &LaunchRun<'_>,
) -> Result<(), AxiomError> {
    let deadline = Deadline::after(Duration::from_secs(10));
    let mut offer = [0; 3];
    let mut received = [None];
    let offer_result = receive(&channel, (&mut offer, &mut received), deadline);
    if matches!(
        run.mode,
        b"expired-deadline" | b"stop-before-handoff" | b"stop-setup-error"
    ) {
        return match offer_result {
            Err(AxiomError::PeerClosed) => Ok(()),
            Err(error) => Err(error),
            Ok(_) => Err(AxiomError::InvalidArgument),
        };
    }
    let message = offer_result?;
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

    let plan = plan_stack(image, run.recipe, (run.case, run.mode))?;

    let port_value = u64::from(port.as_handle()?.to_raw());
    let guest = create_foreign(run.case, port_value)?;
    let extra = if run.mode == b"reject-extra" {
        let decoy = create_foreign("extra-process", port_value)?;
        let thread = thread_create_for(Some(&decoy.process), None)?;
        thread_start_foreign(&thread)?;
        Some(decoy.process)
    } else {
        None
    };
    drop(port);
    let result = prepare(&guest, &plan).and_then(|handoff| {
        offer_guest(
            channel,
            (handoff, &guest.process, guest.address_space),
            (deadline, run, extra.as_ref()),
        )
    });
    if result.is_err() {
        end_guest(&guest.process)?;
    }
    result
}

fn plan_stack<'image, 'file>(
    image: &'image LinuxImage<'file>,
    recipe: &FixtureRecipe,
    (case_id, mode): (&str, &[u8]),
) -> Result<StartPlan<'image, 'file>, AxiomError> {
    let case = recipe
        .cases
        .iter()
        .find(|case| case.id == case_id)
        .ok_or(AxiomError::InvalidImage)?;
    let mut argv = Vec::new();
    argv.try_reserve_exact(case.args.len() + 3)
        .map_err(|_| AxiomError::OutOfMemory)?;
    argv.push(recipe.executable.as_bytes());
    argv.extend(case.args.iter().map(|argument| argument.as_bytes()));
    if mode == b"stop-running" {
        argv.push(b"spin");
    }
    if mode == b"stop-batch" {
        argv.extend([b"batch".as_slice(), b"getuid".as_slice()]);
    }
    if mode == b"performance-uid" {
        argv.push(b"u");
    }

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
    channel: OwnedHandle,
    (mut handoff, process, space): (Handoff, &OwnedHandle, AddressSpace),
    (deadline, run, extra): (Deadline, &LaunchRun<'_>, Option<&OwnedHandle>),
) -> Result<(), AxiomError> {
    let mode = run.mode;
    match mode {
        b"before-handoff" => user_runtime::exit(41),
        b"deadline" => {
            let result = receive(&channel, (&mut [0], &mut []), deadline);
            if result == Err(AxiomError::PeerClosed) {
                return end_guest(process);
            }
            return Err(AxiomError::InvalidArgument);
        }
        b"wrong-label" => {
            handoff.thread = ThreadLabel::new(handoff.thread.raw() ^ (1 << 63))
                .ok_or(AxiomError::InvalidArgument)?;
        }
        b"reject-handoff" => handoff.stack -= 1,
        b"reject-address" => handoff.entry = u64::MAX,
        b"reject-stack" => handoff.stack = 0,
        b"reject-label" => {
            handoff.process = ProcessLabel::new(handoff.process.raw() ^ (1 << 63))
                .ok_or(AxiomError::InvalidArgument)?;
        }
        b"guest-fault" => handoff.entry = FAULT_PROBE_ENTRY,
        _ => {}
    }

    if mode == b"during-handoff" {
        // Close the reply reader before sending the handoff so ACCEPTED must fail.
        let sender = channel.duplicate(Rights::WRITE)?;
        drop(channel);
        send_guest(&sender, (handoff, process, space), (mode, extra))?;
        user_runtime::exit(42);
    }
    send_guest(&channel, (handoff, process, space), (mode, extra))?;
    let mut answer = [0; 3];
    let message = receive(&channel, (&mut answer, &mut []), deadline)?;
    if mode.starts_with(b"reject-") {
        if message.bytes != REJECTED.len() || answer != REJECTED {
            return Err(AxiomError::InvalidArgument);
        }
        if mode != b"reject-rights" {
            check_rejected_process(process, deadline)?;
        }
        if let Some(extra) = extra {
            check_rejected_process(extra, deadline)?;
        }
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
        b"external-end" | b"call-deadline" | b"void-answer" | b"vm-ended" | b"setup-error" => {
            end_on_request(run, process, deadline)?;
        }
        _ => {}
    }
    Ok(())
}

fn send_guest(
    channel: &OwnedHandle,
    (handoff, process, space): (Handoff, &OwnedHandle, AddressSpace),
    (mode, extra): (&[u8], Option<&OwnedHandle>),
) -> Result<(), AxiomError> {
    let space = if mode == b"reject-ended-space" {
        let decoy = decoy_process("ended-space")?;
        end_guest(&decoy.process)?;
        decoy.address_space
    } else {
        space
    };
    let mut space = space.into_owned();
    let full_rights = Rights::READ | Rights::ADMIN;
    let space_rights = if mode == b"reject-space-rights" {
        Rights::READ
    } else {
        Rights::READ | Rights::WRITE
    };
    let rights = if mode == b"reject-rights" {
        Rights::READ
    } else {
        full_rights
    };
    let mut bytes = handoff.encode();
    let invalid_field = match mode {
        b"reject-version" => Some(2..3),
        b"reject-zero-process" => Some(8..16),
        b"reject-zero-thread" => Some(16..24),
        _ => None,
    };
    if let Some(field) = invalid_field {
        bytes
            .get_mut(field)
            .ok_or(AxiomError::InvalidArgument)?
            .fill(0);
    }
    match mode {
        b"reject-short" => channel_send(
            channel,
            &bytes,
            &mut [MessageTransfer::Copy(process, rights)],
        ),
        b"reject-extra" => {
            let extra = extra.ok_or(AxiomError::InvalidHandle)?;
            channel_send(
                channel,
                &bytes,
                &mut [
                    MessageTransfer::Copy(process, rights),
                    MessageTransfer::Move(&mut space, space_rights),
                    MessageTransfer::Copy(extra, full_rights),
                ],
            )
        }
        b"reject-kind" => channel_send(
            channel,
            &bytes,
            &mut [
                MessageTransfer::Move(&mut space, space_rights),
                MessageTransfer::Copy(process, full_rights),
            ],
        ),
        b"reject-long" => {
            let mut oversized = [0; Handoff::SIZE + 1];
            if let Some(prefix) = oversized.get_mut(..Handoff::SIZE) {
                prefix.copy_from_slice(&bytes);
            }
            channel_send(
                channel,
                &oversized,
                &mut [
                    MessageTransfer::Copy(process, full_rights),
                    MessageTransfer::Move(&mut space, space_rights),
                ],
            )
        }
        _ => channel_send(
            channel,
            &bytes,
            &mut [
                MessageTransfer::Copy(process, rights),
                MessageTransfer::Move(&mut space, space_rights),
            ],
        ),
    }
}

fn check_rejected_process(process: &OwnedHandle, deadline: Deadline) -> Result<(), AxiomError> {
    object_wait(process.as_handle()?, Conditions::SETTLED, deadline)?;
    if process_exit_info(process)? != ExitInfo::Ended {
        return Err(AxiomError::InvalidArgument);
    }
    Ok(())
}

fn create_foreign(name: &str, fault_port: u64) -> Result<CreatedProcess, AxiomError> {
    process_create(&ProcessRequest {
        job: 0,
        fault_port,
        version: Version::new(0, 0),
        flags: 0,
        name: Name::new(name)?,
    })
}

fn decoy_process(name: &str) -> Result<CreatedProcess, AxiomError> {
    process_create(&ProcessRequest {
        job: 0,
        fault_port: 0,
        version: CURRENT,
        flags: 0,
        name: Name::new(name)?,
    })
}

fn end_guest(process: &OwnedHandle) -> Result<(), AxiomError> {
    process_end(process)?;
    object_wait(process.as_handle()?, Conditions::SETTLED, Deadline::NEVER)?;
    Ok(())
}

fn end_on_request(
    run: &LaunchRun<'_>,
    process: &OwnedHandle,
    deadline: Deadline,
) -> Result<(), AxiomError> {
    let sync = run.sync.as_handle()?;
    await_signal(sync, b"end", deadline)?;
    if let Some(supervisor) = run.supervisor {
        await_signal(supervisor.as_handle()?, b"go", deadline)?;
    }

    if !matches!(run.mode, b"call-deadline" | b"setup-error") {
        process_end(process)?;
    }
    if run.mode == b"vm-ended" {
        // The supervisor pauses the reaper until the native VM result is known.
        user_runtime::send(sync, b"end", &[])?;
        let mut bytes = [0; 3];
        object_wait(sync, Conditions::READABLE, deadline)?;
        let (length, count) = user_runtime::receive(sync, &mut bytes, &mut [])?;
        let supervisor = run
            .supervisor
            .ok_or(AxiomError::InvalidHandle)?
            .as_handle()?;
        let status = bytes
            .get(..length)
            .filter(|_| count == 0)
            .ok_or(AxiomError::InvalidArgument)?;
        user_runtime::send(supervisor, status, &[])?;
    }
    object_wait(process.as_handle()?, Conditions::SETTLED, deadline)?;
    if process_exit_info(process)? != ExitInfo::Ended {
        return Err(AxiomError::InvalidArgument);
    }
    if run.mode == b"vm-ended" {
        Ok(())
    } else {
        user_runtime::send(sync, b"end", &[])
    }
}

fn await_signal(channel: Handle, expected: &[u8], deadline: Deadline) -> Result<(), AxiomError> {
    let mut bytes = [0; 3];
    object_wait(channel, Conditions::READABLE, deadline)?;
    let (length, count) = user_runtime::receive(channel, &mut bytes, &mut [])?;
    if bytes.get(..length) == Some(expected) && count == 0 {
        Ok(())
    } else {
        Err(AxiomError::InvalidArgument)
    }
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
