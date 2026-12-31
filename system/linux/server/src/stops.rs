//! Private stop controls for one guest run. Each request has a reply channel
//! with room for both its acknowledgement and a later revocation.

use linux_core::lifecycle::{MAX_STOP_CALLERS, RequestId, StopFailure, StopOutcome, Ticket};
use user_runtime::abi::channel::QUEUE_MESSAGES;
use user_runtime::abi::{AxiomError, ObjectKind, Rights};
use user_runtime::{
    Deadline, MessageTransfer, OwnedHandle, WaitEntry, channel_create, channel_receive,
    channel_send,
};

use crate::handoff::receive;

const REQUEST: u8 = 1;
const CANCEL: u8 = 2;
const RELEASE: u8 = 3;
const CHANNEL_BYTES: u32 = 9;
type Packet = [u8; CHANNEL_BYTES as usize];

/// The peer that submits stop IDs for one call to `serve_controlled`.
pub struct StopClient(OwnedHandle);

/// The service end of a stop control channel.
pub struct StopControl(pub(crate) OwnedHandle);

/// A private channel for one request's reply and optional revocation.
pub struct StopReply(OwnedHandle);

/// A notification for one stop request.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum StopNotice {
    Reply(StopOutcome),
    Revoked(StopFailure),
}

/// Creates the endpoints for a single guest run.
///
/// # Errors
///
/// Returns the kernel error if it cannot create the channel.
pub fn stop_control() -> Result<(StopClient, StopControl), AxiomError> {
    let (client, control) = channel_create(CHANNEL_BYTES, 1)?;
    Ok((StopClient(client), StopControl(control)))
}

impl StopClient {
    /// Requests a hold, using an ID unique among this client's active requests.
    ///
    /// # Errors
    ///
    /// Returns the native creation or send error. `Busy` means the service
    /// channel is full and has not accepted this message.
    pub fn request(&self, id: RequestId) -> Result<StopReply, AxiomError> {
        let (reply, mut sender) = channel_create(CHANNEL_BYTES, 0)?;
        channel_send(
            &self.0,
            &packet(REQUEST, id.raw()),
            &mut [MessageTransfer::Move(&mut sender, Rights::WRITE)],
        )?;
        Ok(StopReply(reply))
    }

    /// Cancels an ID, including one that has not received its reply yet.
    ///
    /// # Errors
    ///
    /// Returns the native send error.
    pub fn cancel(&self, id: RequestId) -> Result<(), AxiomError> {
        channel_send(&self.0, &packet(CANCEL, id.raw()), &mut [])
    }

    /// Releases a hold after its `Held` reply. The leader ignores a release
    /// it reads before sending that reply.
    ///
    /// # Errors
    ///
    /// Returns the native send error.
    pub fn release(&self, id: RequestId) -> Result<(), AxiomError> {
        channel_send(&self.0, &packet(RELEASE, id.raw()), &mut [])
    }
}

impl StopReply {
    /// Waits for the reply to this request or a revocation of its live hold.
    /// The sender closes when the hold ends or the service disconnects.
    ///
    /// # Errors
    ///
    /// Returns the native wait or receive error, or `InvalidArgument` for a
    /// malformed notice.
    pub fn wait(&self, deadline: Deadline) -> Result<StopNotice, AxiomError> {
        let mut bytes = Packet::default();
        let message = receive(&self.0, (&mut bytes, &mut []), deadline)?;
        if message.bytes != bytes.len() {
            return Err(AxiomError::InvalidArgument);
        }

        let (tag, value) = fields(bytes);
        match (tag, value) {
            (1, ticket) => Ticket::new(ticket)
                .map(|ticket| StopNotice::Reply(StopOutcome::Held(ticket)))
                .ok_or(AxiomError::InvalidArgument),
            (2, 0) => Ok(StopNotice::Reply(StopOutcome::Cancelled)),
            (3, reason) => Ok(StopNotice::Reply(StopOutcome::Failed(failure(reason)?))),
            (4, reason) => Ok(StopNotice::Revoked(failure(reason)?)),
            _ => Err(AxiomError::InvalidArgument),
        }
    }
}

pub(crate) enum StopCommand {
    Request(RequestId, OwnedHandle),
    Cancel(RequestId),
    Release(RequestId),
}

impl StopControl {
    /// Adopts the read end of a version 1 stop channel made with limits (9, 1).
    ///
    /// # Errors
    ///
    /// Returns an error for an unreadable endpoint or different channel limits.
    pub fn bind(endpoint: OwnedHandle) -> Result<Self, AxiomError> {
        let info = endpoint.info()?;
        if info.kind() != Some(ObjectKind::Channel)
            || !info
                .rights()
                .is_some_and(|rights| rights.contains(Rights::READ))
            || info.max_bytes != CHANNEL_BYTES
            || info.max_handles != 1
        {
            return Err(AxiomError::InvalidArgument);
        }
        Ok(Self(endpoint))
    }

    pub(crate) fn next(&self) -> Result<Option<StopCommand>, AxiomError> {
        let mut bytes = Packet::default();
        let mut handles = [None];
        let message = channel_receive(&self.0, &mut bytes, &mut handles)?;
        if message.bytes != bytes.len() {
            return Ok(None);
        }

        let (tag, id) = fields(bytes);
        let id = RequestId::new(id);
        let command = match (tag, handles) {
            (REQUEST, [Some(reply)])
                if reply.kind() == Some(ObjectKind::Channel)
                    && reply.rights() == Some(Rights::WRITE)
                    && reply
                        .handle
                        .info()
                        .is_ok_and(|info| info.max_bytes >= CHANNEL_BYTES) =>
            {
                Some(StopCommand::Request(id, reply.handle))
            }
            (CANCEL, [None]) => Some(StopCommand::Cancel(id)),
            (RELEASE, [None]) => Some(StopCommand::Release(id)),
            _ => None,
        };
        Ok(command)
    }

    pub(crate) fn reject_queued(&self, reason: StopFailure) {
        // FIFO bounds the requests queued at teardown even if a writer stays open.
        for _ in 0..QUEUE_MESSAGES {
            match self.next() {
                Ok(Some(StopCommand::Request(_, reply))) => {
                    let _reply =
                        send_notice(&reply, StopNotice::Reply(StopOutcome::Failed(reason)));
                }
                Ok(Some(StopCommand::Cancel(_) | StopCommand::Release(_)) | None) => {}
                Err(_) => break,
            }
        }
    }
}

pub(crate) struct Caller {
    pub id: RequestId,
    pub reply: OwnedHandle,
    pub watch: WaitEntry,
    pub acknowledged: bool,
}

pub(crate) struct Stops {
    pub control: StopControl,
    pub callers: [Option<Caller>; MAX_STOP_CALLERS],
}

impl Stops {
    pub(crate) const fn new(control: StopControl) -> Self {
        Self {
            control,
            callers: [const { None }; MAX_STOP_CALLERS],
        }
    }

    pub(crate) fn caller(&mut self, id: RequestId) -> Option<&mut Option<Caller>> {
        self.callers
            .iter_mut()
            .find(|caller| caller.as_ref().is_some_and(|caller| caller.id == id))
    }
}

pub(crate) fn send_notice(reply: &OwnedHandle, notice: StopNotice) -> Result<(), AxiomError> {
    let bytes = match notice {
        StopNotice::Reply(StopOutcome::Held(ticket)) => packet(1, ticket.raw()),
        StopNotice::Reply(StopOutcome::Cancelled) => packet(2, 0),
        StopNotice::Reply(StopOutcome::Failed(reason)) => packet(3, failure_code(reason)),
        StopNotice::Revoked(reason) => packet(4, failure_code(reason)),
    };
    channel_send(reply, &bytes, &mut [])
}

const fn packet(tag: u8, value: u64) -> Packet {
    let [a, b, c, d, e, f, g, h] = value.to_le_bytes();
    [tag, a, b, c, d, e, f, g, h]
}

const fn fields([tag, a, b, c, d, e, f, g, h]: Packet) -> (u8, u64) {
    (tag, u64::from_le_bytes([a, b, c, d, e, f, g, h]))
}

const fn failure_code(reason: StopFailure) -> u64 {
    match reason {
        StopFailure::BeforeHandoff => 1,
        StopFailure::CapacityReached => 2,
        StopFailure::GuestEnding => 3,
        StopFailure::PortClosed => 4,
        StopFailure::WorkerLost => 5,
        StopFailure::AlreadySettled => 6,
    }
}

const fn failure(code: u64) -> Result<StopFailure, AxiomError> {
    match code {
        1 => Ok(StopFailure::BeforeHandoff),
        2 => Ok(StopFailure::CapacityReached),
        3 => Ok(StopFailure::GuestEnding),
        4 => Ok(StopFailure::PortClosed),
        5 => Ok(StopFailure::WorkerLost),
        6 => Ok(StopFailure::AlreadySettled),
        _ => Err(AxiomError::InvalidArgument),
    }
}
