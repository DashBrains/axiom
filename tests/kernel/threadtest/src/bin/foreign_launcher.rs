//! Separate ring-3 launcher program for the `tickets` QEMU test case (ADR 0050).
//!
//! Receives a `WRITE`-only fault port from `foreign-service`, creates a foreign
//! child on it, verifies that an unstarted process handle cannot travel, creates
//! and starts its first thread, sends both process and address-space handles to
//! the service, closes its own handles, and exits.

#![no_std]
#![no_main]

use user_runtime::abi::conditions::Conditions;
use user_runtime::abi::process::{Name, ProcessRequest};
use user_runtime::abi::version::Version;
use user_runtime::abi::{AxiomError, Rights};
use user_runtime::{
    Deadline, MessageTransfer, OwnedHandle, Received, Start, channel_receive, channel_send,
    object_wait, process_create, thread_create_for, thread_start_foreign,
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
    object_wait(channel.as_handle()?, Conditions::READABLE, Deadline::NEVER)?;
    let mut bytes = [0u8; 16];
    let mut received: [Option<Received>; 1] = [None];
    let info = channel_receive(&channel, &mut bytes, &mut received)?;
    assert_eq!(info.handles, 1);
    let [Some(port_recv)] = received else {
        return Err(AxiomError::InvalidHandle);
    };
    let port = port_recv.handle;

    let mut child = process_create(&ProcessRequest {
        job: 0,
        fault_port: u64::from(port.as_handle()?.to_raw()),
        version: Version::new(0, 0),
        flags: 0,
        name: Name::new("launched-foreign")?,
    })?;

    // A process that has not started cannot travel over a channel (ADR 0063).
    assert_eq!(
        channel_send(
            &channel,
            b"early",
            &mut [MessageTransfer::Copy(&child.process, Rights::READ)],
        ),
        Err(AxiomError::Unsupported)
    );

    let thread = thread_create_for(Some(&child.process), Some(Name::new("init")?))?;
    thread_start_foreign(&thread)?;

    let mut space_handle = child.address_space.into_owned();
    channel_send(
        &channel,
        b"child",
        &mut [
            MessageTransfer::Move(
                &mut child.process,
                Rights::READ | Rights::WRITE | Rights::ADMIN,
            ),
            MessageTransfer::Move(&mut space_handle, Rights::READ | Rights::WRITE),
        ],
    )?;

    drop(thread);
    drop(port);
    drop(channel);
    Ok(())
}
