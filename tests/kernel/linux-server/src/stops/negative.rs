//! Drive malformed stop requests through the native private channel.

use alloc::sync::Arc;
use alloc::vec::Vec;
use core::sync::atomic::AtomicUsize;
use linux_core::lifecycle::{ExitStatus, GuestOutcome};
use linux_server::{Handler, RunOptions, StopControl, receive, serve_controlled};
use user_runtime::abi::conditions::Conditions;
use user_runtime::abi::{AxiomError, Rights};
use user_runtime::{
    Deadline, MessageTransfer, OwnedHandle, channel_create, channel_send, fault_port_create,
    object_wait, thread,
};

use super::{Gated, check, gate_message};

const LIMIT: u64 = 16;

pub(super) fn run(
    launcher: OwnedHandle,
    handler: impl Handler,
    deadline: Deadline,
) -> Result<(), AxiomError> {
    let (client, control) = channel_create(9, 1)?;
    let control = StopControl::bind(control)?;
    let writer = client.duplicate(Rights::WRITE)?;
    drop(client);
    let (worker, driver) = channel_create(3, 0)?;
    let driver = thread::spawn(move || exercise(&writer, &driver, deadline))?;
    let handler = Gated {
        handler,
        worker,
        mode: b"stop-invalid-control",
        calls: Arc::new(AtomicUsize::new(0)),
    };
    let result = serve_controlled(launcher, handler, (RunOptions { deadline }, control));
    driver.join()??;
    check(result? == GuestOutcome::Exited(ExitStatus::new(37)))
}

fn exercise(
    client: &OwnedHandle,
    worker: &OwnedHandle,
    deadline: Deadline,
) -> Result<(), AxiomError> {
    gate_message(worker, b"at", deadline)?;
    channel_send(client, &[0xff], &mut [])?;
    send(client, (0xff, 99), &mut [], deadline)?;
    let port = fault_port_create()?;
    send(
        client,
        (1, 100),
        &mut [MessageTransfer::Copy(&port, Rights::WRITE)],
        deadline,
    )?;
    let (short, mut writer) = channel_create(1, 0)?;
    send(
        client,
        (1, 101),
        &mut [MessageTransfer::Move(&mut writer, Rights::WRITE)],
        deadline,
    )?;
    check(short_reply(&short, deadline) == Err(AxiomError::PeerClosed))?;
    repeated_reply_endpoint(client, deadline)?;

    let (full, mut writer) = channel_create(9, 0)?;
    for _ in 0..4 {
        channel_send(&writer, &[0], &mut [])?;
    }
    send(
        client,
        (1, 1),
        &mut [MessageTransfer::Move(&mut writer, Rights::WRITE)],
        deadline,
    )?;

    let mut replies = Vec::new();
    for id in 2..=LIMIT {
        replies.push((id, request(client, id, deadline)?));
    }
    let overflow = request(client, LIMIT + 1, deadline)?;
    check(notice(&overflow, deadline)? == (3, 2))?;
    let duplicate = request(client, 2, deadline)?;
    check(notice(&duplicate, deadline) == Err(AxiomError::PeerClosed))?;

    let Some((id, previous)) = replies.first_mut() else {
        return Err(AxiomError::InvalidArgument);
    };
    send(client, (2, *id), &mut [], deadline)?;
    check(notice(previous, deadline)? == (2, 0))?;
    *previous = request(client, *id, deadline)?;
    channel_send(worker, b"go", &mut [])?;

    let mut held = None;
    for (_, reply) in &replies {
        let (tag, ticket) = notice(reply, deadline)?;
        check(tag == 1 && ticket != 0 && held.is_none_or(|held| held == ticket))?;
        held = Some(ticket);
    }
    for _ in 0..4 {
        short_reply(&full, deadline)?;
    }
    check(short_reply(&full, deadline) == Err(AxiomError::PeerClosed))?;
    for (id, reply) in replies {
        send(client, (3, id), &mut [], deadline)?;
        check(notice(&reply, deadline) == Err(AxiomError::PeerClosed))?;
    }
    Ok(())
}

fn repeated_reply_endpoint(client: &OwnedHandle, deadline: Deadline) -> Result<(), AxiomError> {
    let (reply, writer) = channel_create(9, 0)?;
    let first = 200;
    let slots = u64::try_from(user_runtime::abi::wait_set::OBJECT_ENTRIES)
        .map_err(|_| AxiomError::InvalidArgument)?;
    let extra = first + slots;
    for id in first..=extra {
        send(
            client,
            (1, id),
            &mut [MessageTransfer::Copy(&writer, Rights::WRITE)],
            deadline,
        )?;
    }
    for id in first..extra {
        send(client, (2, id), &mut [], deadline)?;
        check(notice(&reply, deadline)? == (2, 0))?;
    }
    send(client, (2, extra), &mut [], deadline)?;
    drop(writer);
    check(notice(&reply, deadline) == Err(AxiomError::PeerClosed))
}

fn request(client: &OwnedHandle, id: u64, deadline: Deadline) -> Result<OwnedHandle, AxiomError> {
    let (reply, mut writer) = channel_create(9, 0)?;
    send(
        client,
        (1, id),
        &mut [MessageTransfer::Move(&mut writer, Rights::WRITE)],
        deadline,
    )?;
    Ok(reply)
}

#[expect(
    clippy::too_many_arguments,
    reason = "native packet, transfer and deadline"
)]
fn send(
    client: &OwnedHandle,
    (tag, id): (u8, u64),
    grants: &mut [MessageTransfer<'_>],
    deadline: Deadline,
) -> Result<(), AxiomError> {
    let [a, b, c, d, e, f, g, h] = id.to_le_bytes();
    let packet = [tag, a, b, c, d, e, f, g, h];
    object_wait(client.as_handle()?, Conditions::WRITABLE, deadline)?;
    channel_send(client, &packet, grants)
}

fn notice(reply: &OwnedHandle, deadline: Deadline) -> Result<(u8, u64), AxiomError> {
    let mut packet = [0; 9];
    let message = receive(reply, (&mut packet, &mut []), deadline)?;
    check(message.bytes == 9)?;
    let [tag, a, b, c, d, e, f, g, h] = packet;
    Ok((tag, u64::from_le_bytes([a, b, c, d, e, f, g, h])))
}

fn short_reply(reply: &OwnedHandle, deadline: Deadline) -> Result<(), AxiomError> {
    receive(reply, (&mut [0], &mut []), deadline).map(|_| ())
}
