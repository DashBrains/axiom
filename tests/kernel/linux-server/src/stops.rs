//! Stop requests against the real service with a handler gated on named calls.

use alloc::sync::Arc;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicUsize, Ordering};
use core::time::Duration;
use linux_core::calls::{AbortReason, CallOutcome, LinuxCall};
use linux_core::lifecycle::{
    EndCause, ExitStatus, GuestOutcome, RequestId, StopFailure, StopOutcome, Ticket,
    TransportFailure,
};
use linux_server::{
    GuestAccess, Handler, RunOptions, StopClient, StopNotice, StopReply, receive, serve,
    serve_controlled, stop_control,
};
use user_runtime::abi::{AxiomError, Rights, memory::AddressSpaceInfo};
use user_runtime::{Deadline, OwnedHandle, channel_create, channel_send, thread};

use super::{await_signal, signal};

mod negative;

const FIRST: RequestId = RequestId::new(1);
const SECOND: RequestId = RequestId::new(2);
const NEXT: RequestId = RequestId::new(3);
const FENCE: RequestId = RequestId::new(4);

pub(super) fn run(
    launcher: OwnedHandle,
    handler: impl Handler,
    (mode, sync, deadline): (&'static [u8], Option<Arc<OwnedHandle>>, Deadline),
) -> Result<(), AxiomError> {
    let options = RunOptions { deadline };
    let exited = GuestOutcome::Exited(ExitStatus::new(37));
    if mode == b"stop-cost" {
        return check(serve(launcher, handler, options)? == exited);
    }
    if mode == b"stop-invalid-control" {
        return negative::run(launcher, handler, deadline);
    }

    let (client, control) = stop_control()?;
    if mode == b"stop-setup-error" {
        let reply = client.request(FIRST)?;
        let (writer, _peer) = channel_create(1, 0)?;
        let mut filled = Vec::new();
        loop {
            match writer.duplicate(Rights::WRITE) {
                Ok(handle) => filled.push(handle),
                Err(AxiomError::OutOfMemory) => break,
                Err(error) => return Err(error),
            }
        }
        let result = serve_controlled(launcher, handler, (options, control));
        let failed = StopNotice::Reply(StopOutcome::Failed(StopFailure::BeforeHandoff));
        return check(
            result == Err(AxiomError::OutOfMemory) && reply.wait(Deadline::PASSED)? == failed,
        );
    }
    if mode == b"stop-before-handoff" {
        let reply = client.request(FIRST)?;
        let result = serve_controlled(launcher, handler, (options, control))?;
        let failed = StopNotice::Reply(StopOutcome::Failed(StopFailure::BeforeHandoff));
        return check(
            result == GuestOutcome::Ended(EndCause::Timeout)
                && reply.wait(Deadline::PASSED)? == failed,
        );
    }
    let (worker, driver) = channel_create(3, 0)?;
    let calls = Arc::new(AtomicUsize::new(0));
    let observed = Arc::clone(&calls);
    let driver = thread::spawn(move || {
        let deadline = if mode == b"stop-held-deadline" {
            Deadline::after(Duration::from_secs(8))
        } else {
            deadline
        };
        exercise(
            client,
            (&driver, sync.as_deref()),
            (mode, deadline, &observed),
        )
    })?;

    let handler = Gated {
        handler,
        worker,
        mode,
        calls,
    };
    let outcome = serve_controlled(launcher, handler, (options, control));
    driver.join()??;
    let expected = match mode {
        b"stop-outside" | b"stop-running" => GuestOutcome::Ended(EndCause::External),
        b"stop-worker" => GuestOutcome::TransportFailed(TransportFailure::WorkerLost),
        b"stop-held-deadline" => GuestOutcome::Ended(EndCause::Timeout),
        _ => exited,
    };
    check(outcome? == expected)
}

struct Gated<H> {
    handler: H,
    worker: OwnedHandle,
    mode: &'static [u8],
    calls: Arc<AtomicUsize>,
}

impl<H: Handler> Gated<H> {
    fn gate(&self) -> Result<(), AxiomError> {
        channel_send(&self.worker, b"at", &mut [])?;
        gate_message(&self.worker, b"go", Deadline::NEVER)
    }
}

impl<H: Handler> Handler for Gated<H> {
    fn accepted(&mut self, bounds: AddressSpaceInfo) -> Result<(), AxiomError> {
        if matches!(self.mode, b"stop-worker" | b"stop-before-first") {
            self.gate()?;
        }
        if self.mode == b"stop-worker" {
            return Err(AxiomError::OutOfMemory);
        }
        self.handler.accepted(bounds)
    }

    fn syscall(&mut self, call: LinuxCall, access: GuestAccess<'_, '_>) -> CallOutcome {
        let gate = if matches!(call, LinuxCall::Getuid) {
            let previous = self.calls.fetch_add(1, Ordering::Release);
            previous == 0
                && !matches!(
                    self.mode,
                    b"stop-exit" | b"stop-marked" | b"stop-before-first"
                )
        } else {
            matches!(call, LinuxCall::ExitGroup(_)) && self.mode == b"stop-exit"
        };
        if gate && self.gate().is_err() {
            return CallOutcome::Abort(AbortReason::CopyBroken);
        }
        self.handler.syscall(call, access)
    }
}

fn exercise(
    client: StopClient,
    (worker, monitor): (&OwnedHandle, Option<&OwnedHandle>),
    (mode, deadline, calls): (&[u8], Deadline, &AtomicUsize),
) -> Result<(), AxiomError> {
    if mode == b"stop-running" {
        let monitor = monitor.ok_or(AxiomError::InvalidHandle)?.as_handle()?;
        await_signal(monitor, b"go")?;
        let first = client.request(FIRST)?;
        let _ticket = held(&first, deadline)?;
        signal(monitor, b"end")?;
        return check(first.wait(deadline)? == StopNotice::Revoked(StopFailure::GuestEnding));
    }
    if mode == b"stop-marked" {
        let monitor = monitor.ok_or(AxiomError::InvalidHandle)?.as_handle()?;
        await_signal(monitor, b"go")?;
        let first = client.request(FIRST)?;
        let _ticket = held(&first, deadline)?;
        check(calls.load(Ordering::Acquire) == 0)?;
        client.release(FIRST)?;
        return closed(&first, deadline);
    }

    gate_message(worker, b"at", deadline)?;
    let first = client.request(FIRST)?;
    if mode == b"stop-queue-close" {
        drop(client);
        check(first.wait(deadline)? == StopNotice::Reply(StopOutcome::Cancelled))?;
        return channel_send(worker, b"go", &mut []);
    }
    if mode == b"stop-before-first" {
        fence(&client, deadline)?;
        channel_send(worker, b"go", &mut [])?;
        let _ticket = held(&first, deadline)?;
        check(calls.load(Ordering::Acquire) == 0)?;
        client.release(FIRST)?;
        return closed(&first, deadline);
    }
    if mode == b"stop-delivered" {
        fence(&client, deadline)?;
        channel_send(worker, b"go", &mut [])?;
        let _ticket = held(&first, deadline)?;
        check(calls.load(Ordering::Acquire) == 1)?;
        client.release(FIRST)?;
        return closed(&first, deadline);
    }

    if mode == b"stop-release" {
        client.release(FIRST)?;
        fence(&client, deadline)?;
    }
    let second = client.request(SECOND)?;
    fence(&client, deadline)?;
    channel_send(worker, b"go", &mut [])?;
    let failure = match mode {
        b"stop-exit" => Some(StopFailure::GuestEnding),
        b"stop-worker" => Some(StopFailure::WorkerLost),
        _ => None,
    };
    if let Some(reason) = failure {
        let failed = StopNotice::Reply(StopOutcome::Failed(reason));
        return check(first.wait(deadline)? == failed && second.wait(deadline)? == failed);
    }

    let ticket = held(&first, deadline)?;
    check(held(&second, deadline)? == ticket)?;
    if mode == b"stop-held-deadline" {
        let next = client.request(NEXT)?;
        fence(&client, deadline)?;
        let revoked = StopNotice::Revoked(StopFailure::GuestEnding);
        let failed = StopNotice::Reply(StopOutcome::Failed(StopFailure::GuestEnding));
        return check(
            first.wait(deadline)? == revoked
                && second.wait(deadline)? == revoked
                && next.wait(deadline)? == failed,
        );
    }
    if mode == b"stop-outside" {
        let next = client.request(NEXT)?;
        fence(&client, deadline)?;
        let monitor = monitor.ok_or(AxiomError::InvalidHandle)?.as_handle()?;
        signal(monitor, b"end")?;
        let revoked = StopNotice::Revoked(StopFailure::GuestEnding);
        let failed = StopNotice::Reply(StopOutcome::Failed(StopFailure::GuestEnding));
        return check(
            first.wait(deadline)? == revoked
                && second.wait(deadline)? == revoked
                && next.wait(deadline)? == failed,
        );
    }

    if mode == b"stop-lost-caller" {
        drop(first);
    } else {
        client.release(FIRST)?;
        closed(&first, deadline)?;
    }
    check(calls.load(Ordering::Acquire) == 1)?;
    if matches!(mode, b"stop-release" | b"stop-lost-caller") {
        let next = client.request(NEXT)?;
        fence(&client, deadline)?;
        client.release(SECOND)?;
        check(held(&next, deadline)? != ticket)?;
        check(calls.load(Ordering::Acquire) == 1)?;
        client.cancel(NEXT)?;
        closed(&next, deadline)
    } else {
        let next = client.request(NEXT)?;
        fence(&client, deadline)?;
        // The reply peer for a pending request can outlive the controller.
        drop(client);
        check(next.wait(deadline)? == StopNotice::Reply(StopOutcome::Cancelled))?;
        closed(&second, deadline)
    }
}

fn gate_message(
    worker: &OwnedHandle,
    expected: &[u8; 2],
    deadline: Deadline,
) -> Result<(), AxiomError> {
    let mut bytes = [0; 2];
    let message = receive(worker, (&mut bytes, &mut []), deadline)?;
    check(message.bytes == 2 && &bytes == expected)
}

fn fence(client: &StopClient, deadline: Deadline) -> Result<(), AxiomError> {
    let reply = client.request(FENCE)?;
    client.cancel(FENCE)?;
    check(reply.wait(deadline)? == StopNotice::Reply(StopOutcome::Cancelled))
}

fn held(reply: &StopReply, deadline: Deadline) -> Result<Ticket, AxiomError> {
    match reply.wait(deadline)? {
        StopNotice::Reply(StopOutcome::Held(ticket)) => Ok(ticket),
        StopNotice::Reply(_) | StopNotice::Revoked(_) => Err(AxiomError::InvalidArgument),
    }
}

fn closed(reply: &StopReply, deadline: Deadline) -> Result<(), AxiomError> {
    check(reply.wait(deadline) == Err(AxiomError::PeerClosed))
}

#[expect(
    clippy::fn_params_excessive_bools,
    reason = "returns a test assertion as a native error"
)]
fn check(ok: bool) -> Result<(), AxiomError> {
    if ok {
        Ok(())
    } else {
        Err(AxiomError::InvalidArgument)
    }
}
