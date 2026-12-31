//! Connection negotiation and requests for boot services.

use core::fmt;

use abi::channel::{MAX_BYTES, MAX_HANDLES, MESSAGE_HANDLES};
use abi::conditions::Conditions;
use abi::{AxiomError, Handle, ObjectKind, Rights};
use wire::{ClientRoom, Hello, HelloReply, HelloStatus, Version};

use crate::messages::send_to;
use crate::{
    ChannelCall, Deadline, MessageTransfer, OwnedHandle, Received, channel_call, channel_create,
    channel_receive, channel_send, object_wait,
};

/// An unsuccessful synchronous request to a native service.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ServiceRequestError {
    /// The kernel refused the send before queuing it.
    Channel(AxiomError),
    /// The send found a closed peer and no reply was queued.
    Gone,
    /// The request may have run, but its reply was lost or timed out.
    OutcomeUnknown,
}

impl fmt::Display for ServiceRequestError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Channel(error) => write!(f, "{error:?}"),
            Self::Gone => f.write_str("the service is gone"),
            Self::OutcomeUnknown => f.write_str("request outcome unknown"),
        }
    }
}

impl core::error::Error for ServiceRequestError {}

/// Connection negotiation failed before the client could send a request.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ServiceConnectError {
    Channel(AxiomError),
    Refused(wire::Outcome),
    Malformed(wire::Error),
}

impl fmt::Display for ServiceConnectError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Channel(AxiomError::PeerClosed) => f.write_str("the service is gone"),
            Self::Channel(error) => write!(f, "{error:?}"),
            Self::Refused(outcome) => match HelloStatus::from_code(outcome.0) {
                Some(HelloStatus::Busy) => f.write_str("the service is busy"),
                Some(HelloStatus::Unsupported) => f.write_str("unsupported protocol version"),
                Some(HelloStatus::Accepted) | None => {
                    write!(f, "connection refused (outcome {})", outcome.0)
                }
            },
            Self::Malformed(error) => write!(f, "invalid connection reply ({error})"),
        }
    }
}

impl core::error::Error for ServiceConnectError {}

/// A request's bytes, handle transfers and deadline.
pub struct ServiceCall<'a, 'transfer> {
    pub request: &'a [u8],
    pub transfers: &'a mut [MessageTransfer<'transfer>],
    pub deadline: Deadline,
}

/// Creates a pair for the requests and replies of a service.
///
/// # Errors
///
/// Returns the channel allocation error.
pub fn service_channel() -> Result<(OwnedHandle, OwnedHandle), AxiomError> {
    let bytes = u32::try_from(MAX_BYTES).map_err(|_| AxiomError::InvalidArgument)?;
    let handles = u32::try_from(MAX_HANDLES).map_err(|_| AxiomError::InvalidArgument)?;
    channel_create(bytes, handles)
}

/// Creates a pair for stream messages, which carry no handles.
///
/// # Errors
///
/// Returns the channel allocation error.
pub fn stream_channel() -> Result<(OwnedHandle, OwnedHandle), AxiomError> {
    let bytes = u32::try_from(MAX_BYTES).map_err(|_| AxiomError::InvalidArgument)?;
    channel_create(bytes, 0)
}

/// Allocates a client channel with the service protocol's envelope and
/// moves its reader to the connect endpoint. HELLO replies on the client end.
///
/// # Errors
///
/// Returns a channel error, a refusal, or a malformed HELLO reply.
pub fn connect_service(
    service: Handle,
    version: Version,
    deadline: Deadline,
) -> Result<OwnedHandle, ServiceConnectError> {
    let (near, mut far) = service_channel().map_err(ServiceConnectError::Channel)?;
    let hello = Hello::new(version);
    let rights = Rights::READ | Rights::WRITE;
    send_to(
        service,
        &hello.encode(),
        &mut [MessageTransfer::Move(&mut far, rights)],
    )
    .map_err(ServiceConnectError::Channel)?;

    wait_service(&near, deadline).map_err(ServiceConnectError::Channel)?;
    let mut bytes = [0; MAX_BYTES];
    let (length, count) =
        receive_service(&near, &mut bytes).map_err(ServiceConnectError::Channel)?;
    let reply = HelloReply::decode(hello, bytes.get(..length).unwrap_or(&[]), count)
        .map_err(ServiceConnectError::Malformed)?;
    if !reply.accepted() {
        return Err(ServiceConnectError::Refused(reply.status));
    }

    Ok(near)
}

/// Receives and validates one HELLO. A refused or malformed connection is
/// closed. A channel smaller than the largest reply receives Unsupported
/// if it can carry the HELLO reply.
///
/// # Errors
///
/// Returns a connect endpoint receive error, including `PeerClosed`
/// when the service can receive no more clients.
pub fn accept_service(
    entry: &OwnedHandle,
    version: Version,
    (largest_reply, room): (usize, ClientRoom),
) -> Result<Option<(OwnedHandle, Version)>, AxiomError> {
    let capacity = ServiceReplyCapacity {
        bytes: largest_reply,
        handles: 0,
    };
    accept_service_with_capacity(entry, version, (capacity, room))
}

/// Capacity the client channel must have for every service reply.
#[derive(Clone, Copy, Debug)]
pub struct ServiceReplyCapacity {
    pub bytes: usize,
    pub handles: u32,
}

/// Accepts a HELLO only if the channel can carry replies with the required bytes and handles.
///
/// # Errors
///
/// The receive errors of [`accept_service`].
pub fn accept_service_with_capacity(
    entry: &OwnedHandle,
    version: Version,
    (capacity, room): (ServiceReplyCapacity, ClientRoom),
) -> Result<Option<(OwnedHandle, Version)>, AxiomError> {
    let mut bytes = [0; Hello::SIZE];
    let mut received = [None];
    let message = channel_receive(entry, &mut bytes, &mut received)?;
    let (Ok(hello), [Some(endpoint)]) = (
        Hello::decode(bytes.get(..message.bytes).unwrap_or(&[]), message.handles),
        received,
    ) else {
        return Ok(None);
    };
    let needed = Rights::READ | Rights::WRITE;
    if endpoint.kind() != Some(ObjectKind::Channel)
        || !endpoint
            .rights()
            .is_some_and(|rights| rights.contains(needed))
    {
        return Ok(None);
    }

    let endpoint = endpoint.handle;
    let Ok(info) = endpoint.info() else {
        return Ok(None);
    };
    let max_bytes = info.max_bytes as usize;
    if max_bytes < HelloReply::SIZE || info.peer_has_no_reader {
        return Ok(None);
    }
    let reply = if max_bytes < capacity.bytes || info.max_handles < capacity.handles {
        HelloReply {
            status: HelloStatus::Unsupported.into(),
            version,
        }
    } else {
        HelloReply::negotiate(hello, version, room)
    };
    if channel_send(&endpoint, &reply.encode(hello), &mut []).is_err() || !reply.accepted() {
        return Ok(None);
    }

    Ok(Some((endpoint, hello.version)))
}

/// Waits for an ordinary service message without consuming it.
///
/// # Errors
///
/// The errors of [`object_wait`], including `TimedOut`.
pub fn wait_service(endpoint: &OwnedHandle, deadline: Deadline) -> Result<(), AxiomError> {
    object_wait(endpoint.as_handle()?, Conditions::READABLE, deadline).map(|_| ())
}

/// Receives an ordinary service message. Drops any handles that came with it.
///
/// # Errors
///
/// The errors of `channel_receive`.
pub fn receive_service(
    client: &OwnedHandle,
    reply: &mut [u8],
) -> Result<(usize, usize), AxiomError> {
    let mut handles: [Option<Received>; MESSAGE_HANDLES] = [const { None }; MESSAGE_HANDLES];
    let message = channel_receive(client, reply, &mut handles)?;
    Ok((message.bytes, message.handles))
}

/// Queues one request and waits for the kernel to match its reply. Received
/// handles are dropped. The client still sees their count for validation.
///
/// # Errors
///
/// A gone service has no reader or writer at request commit. An unknown
/// outcome means the request was queued and might have run.
pub fn request_service(
    client: &OwnedHandle,
    call: ServiceCall<'_, '_>,
    reply: &mut [u8],
) -> Result<(usize, usize), ServiceRequestError> {
    let mut received = [const { None }; MAX_HANDLES];
    let message = channel_call(
        client,
        ChannelCall {
            request: call.request,
            transfers: call.transfers,
            reply,
            received: &mut received,
            deadline: call.deadline,
        },
    )
    .map_err(|error| {
        if error == AxiomError::PeerClosed {
            ServiceRequestError::Gone
        } else if error == AxiomError::OutcomeUnknown {
            ServiceRequestError::OutcomeUnknown
        } else {
            ServiceRequestError::Channel(error)
        }
    })?;
    Ok((message.bytes, message.handles))
}
