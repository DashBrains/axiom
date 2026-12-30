//! Owned handles and typed operations for the message ABI.

use abi::channel::{
    self, CallRequest, ChannelPair, HandleTransfer, MESSAGE_HANDLES, MessageInfo, ReceivedHandle,
    TransferOperation,
};
use abi::{AxiomError, Handle, ObjectKind, Rights, syscall as numbers};

use crate::{
    Deadline, address, address_mut, close, close_quietly, duplicate, handle_from, raw, syscall,
    syscall_six,
};

/// Owns a handle in this process. A successful move empties it. Closing
/// or dropping an empty owner has no effect.
#[derive(Debug)]
pub struct OwnedHandle {
    handle: Option<Handle>,
}

impl OwnedHandle {
    /// Takes ownership of a handle obtained from a raw-handle API. The
    /// caller gives up its responsibility to close or move that value.
    pub const fn adopt(handle: Handle) -> Self {
        Self {
            handle: Some(handle),
        }
    }

    /// Hands ownership back to a raw-handle API.
    ///
    /// # Errors
    ///
    /// `InvalidHandle` if this owner has already given up the handle.
    pub fn into_handle(mut self) -> Result<Handle, AxiomError> {
        self.handle.take().ok_or(AxiomError::InvalidHandle)
    }

    /// Closes this handle. A moved owner is already empty.
    ///
    /// # Errors
    ///
    /// `InvalidHandle` if an external caller already closed the live handle.
    pub fn close(mut self) -> Result<(), AxiomError> {
        self.handle.take().map_or(Ok(()), close)
    }

    /// Queries this handle's kind, rights and other metadata.
    ///
    /// # Errors
    ///
    /// `InvalidHandle` if this owner no longer has a live handle.
    pub fn info(&self) -> Result<HandleInfo, AxiomError> {
        handle_info(self.as_handle()?)
    }

    /// Duplicates this handle with the requested rights.
    ///
    /// # Errors
    ///
    /// The errors of [`duplicate`], or `InvalidHandle` after a move.
    pub fn duplicate(&self, rights: Rights) -> Result<Self, AxiomError> {
        duplicate(self.as_handle()?, rights).map(Self::adopt)
    }

    /// Builds a readiness entry for [`crate::channel_wait`].
    ///
    /// # Errors
    ///
    /// `InvalidHandle` if this owner has already given up the handle.
    pub fn wait_entry(
        &self,
        condition: channel::WaitCondition,
    ) -> Result<channel::WaitEntry, AxiomError> {
        Ok(channel::WaitEntry::new(self.as_handle()?, condition))
    }

    /// Borrows the raw value for an operation that accepts a raw handle.
    ///
    /// # Errors
    ///
    /// `InvalidHandle` if this owner has moved the handle.
    pub fn as_handle(&self) -> Result<Handle, AxiomError> {
        self.handle.ok_or(AxiomError::InvalidHandle)
    }
}

impl Drop for OwnedHandle {
    fn drop(&mut self) {
        if let Some(handle) = self.handle.take() {
            close_quietly(handle);
        }
    }
}

/// How a message transfers a handle. A failed send leaves every owner
/// intact. The lent variants accept only memory without execute rights.
pub enum MessageTransfer<'a> {
    Move(&'a mut OwnedHandle, Rights),
    Copy(&'a OwnedHandle, Rights),
    MoveLent(&'a mut OwnedHandle, Rights),
    CopyLent(&'a OwnedHandle, Rights),
}

impl MessageTransfer<'_> {
    fn record(&self) -> Result<HandleTransfer, AxiomError> {
        let (operation, owner, rights) = match self {
            Self::Move(owner, rights) => (TransferOperation::Move, &**owner, *rights),
            Self::Copy(owner, rights) => (TransferOperation::Copy, *owner, *rights),
            Self::MoveLent(owner, rights) => (TransferOperation::MoveLent, &**owner, *rights),
            Self::CopyLent(owner, rights) => (TransferOperation::CopyLent, *owner, *rights),
        };
        Ok(HandleTransfer::new(owner.as_handle()?, operation, rights))
    }

    fn sent(&mut self) {
        match self {
            Self::Move(owner, _) | Self::MoveLent(owner, _) => owner.handle = None,
            Self::Copy(_, _) | Self::CopyLent(_, _) => {}
        }
    }
}

/// A received handle and its granted kind and rights.
#[derive(Debug)]
pub struct Received {
    pub handle: OwnedHandle,
    pub raw_kind: u32,
    pub raw_rights: u32,
}

impl Received {
    /// The kind, if this runtime knows it.
    pub fn kind(&self) -> Option<ObjectKind> {
        kind_from(self.raw_kind)
    }

    /// The rights, if this runtime knows all of their bits.
    pub fn rights(&self) -> Option<Rights> {
        rights_from(self.raw_rights)
    }
}

/// Metadata for a message taken from the queue.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Message {
    pub bytes: usize,
    pub handles: usize,
    pub sender_label: u64,
}

/// Metadata for a live handle.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct HandleInfo {
    pub raw_kind: u32,
    pub raw_rights: u32,
    pub label: u64,
    pub max_bytes: u32,
    pub max_handles: u32,
    pub peer_has_no_reader: bool,
}

impl HandleInfo {
    /// The kind, if this runtime knows it.
    pub fn kind(&self) -> Option<ObjectKind> {
        kind_from(self.raw_kind)
    }

    /// The rights, if this runtime knows all of their bits.
    pub fn rights(&self) -> Option<Rights> {
        rights_from(self.raw_rights)
    }
}

/// Creates two connected endpoints, each with its only reader.
///
/// # Errors
///
/// `InvalidArgument` for invalid limits, or `OutOfMemory` if the pair
/// or its handles cannot be allocated.
pub fn channel_create(
    max_bytes: u32,
    max_handles: u32,
) -> Result<(OwnedHandle, OwnedHandle), AxiomError> {
    let mut pair = ChannelPair::default();
    syscall(
        numbers::CHANNEL_CREATE,
        [
            u64::from(max_bytes),
            u64::from(max_handles),
            address_mut(core::slice::from_mut(&mut pair)),
            0,
            0,
        ],
    )?;
    let first = handle_from(pair.first).map(OwnedHandle::adopt);
    let second = handle_from(pair.second).map(OwnedHandle::adopt);
    Ok((first?, second?))
}

/// Queues one message. On success each moved owner becomes empty.
///
/// # Errors
///
/// Returns the kernel's send error, including `Busy` if the destination
/// queue is full. A transfer or endpoint that already moved is `InvalidHandle`.
pub fn channel_send(
    endpoint: &OwnedHandle,
    bytes: &[u8],
    transfers: &mut [MessageTransfer<'_>],
) -> Result<(), AxiomError> {
    send_to(endpoint.as_handle()?, bytes, transfers)
}

pub(crate) fn send_to(
    endpoint: Handle,
    bytes: &[u8],
    transfers: &mut [MessageTransfer<'_>],
) -> Result<(), AxiomError> {
    let mut records = [HandleTransfer::default(); MESSAGE_HANDLES];
    let records = encode_transfers(transfers, &mut records)?;
    let length = u32::try_from(bytes.len()).map_err(|_| AxiomError::InvalidArgument)?;
    syscall(
        numbers::CHANNEL_SEND,
        [
            raw(endpoint),
            address(bytes),
            u64::from(length),
            address(records),
            records.len() as u64,
        ],
    )?;
    for transfer in transfers {
        transfer.sent();
    }
    Ok(())
}

/// Takes one message, replacing only the handle slots it fills.
///
/// # Errors
///
/// Returns the kernel's receive error, including `Busy` if the queue is
/// empty and a writer remains. A moved endpoint is `InvalidHandle`.
pub fn channel_receive(
    endpoint: &OwnedHandle,
    bytes: &mut [u8],
    handles: &mut [Option<Received>],
) -> Result<Message, AxiomError> {
    let endpoint = endpoint.as_handle()?;
    let mut records = [ReceivedHandle::default(); MESSAGE_HANDLES];
    let count = handles.len().min(MESSAGE_HANDLES);
    let length = u32::try_from(bytes.len()).map_err(|_| AxiomError::InvalidArgument)?;
    let mut info = MessageInfo::default();
    syscall_six(
        numbers::CHANNEL_RECEIVE,
        [
            raw(endpoint),
            address_mut(bytes),
            u64::from(length),
            address_mut(&mut records),
            count as u64,
            address_mut(core::slice::from_mut(&mut info)),
        ],
    )?;
    receive_records(records, info, handles)
}

/// The request and reply buffers for a channel call.
pub struct ChannelCall<'a, 'transfer> {
    pub request: &'a [u8],
    pub transfers: &'a mut [MessageTransfer<'transfer>],
    pub reply: &'a mut [u8],
    pub received: &'a mut [Option<Received>],
    pub deadline: Deadline,
}

/// Sends a request and waits for its reply. The first two request bytes
/// are restored in the reply. Transfers move on success or `OutcomeUnknown`.
///
/// # Errors
///
/// Returns a syscall error. `OutcomeUnknown` means the request was queued
/// and the service may have acted. Other errors leave the source handles,
/// and so does `TimedOut` if the deadline passed before that.
pub fn channel_call(
    endpoint: &OwnedHandle,
    call: ChannelCall<'_, '_>,
) -> Result<Message, AxiomError> {
    let endpoint = endpoint.as_handle()?;
    let mut transfers = [HandleTransfer::default(); MESSAGE_HANDLES];
    let transfers = encode_transfers(call.transfers, &mut transfers)?;
    let mut received = [ReceivedHandle::default(); MESSAGE_HANDLES];
    let mut info = MessageInfo::default();
    let request = CallRequest {
        request_bytes: address(call.request),
        request_handles: address(transfers),
        reply_bytes: address_mut(call.reply),
        reply_handles: address_mut(&mut received),
        info: address_mut(core::slice::from_mut(&mut info)),
        request_length: u32::try_from(call.request.len())
            .map_err(|_| AxiomError::InvalidArgument)?,
        request_count: u32::try_from(transfers.len()).map_err(|_| AxiomError::InvalidArgument)?,
        reply_capacity: u32::try_from(call.reply.len()).map_err(|_| AxiomError::InvalidArgument)?,
        reply_count: u32::try_from(call.received.len().min(MESSAGE_HANDLES))
            .map_err(|_| AxiomError::InvalidArgument)?,
        flags: 0,
        reserved: 0,
    };
    let result = syscall(
        numbers::CHANNEL_CALL,
        [
            raw(endpoint),
            address(core::slice::from_ref(&request)),
            call.deadline.to_raw(),
            0,
            0,
        ],
    );
    if matches!(result, Ok(_) | Err(AxiomError::OutcomeUnknown)) {
        for transfer in call.transfers {
            transfer.sent();
        }
    }
    result?;
    receive_records(received, info, call.received).map_err(|_| AxiomError::OutcomeUnknown)
}

fn encode_transfers<'a>(
    transfers: &[MessageTransfer<'_>],
    records: &'a mut [HandleTransfer; MESSAGE_HANDLES],
) -> Result<&'a [HandleTransfer], AxiomError> {
    let records = records
        .get_mut(..transfers.len())
        .ok_or(AxiomError::InvalidArgument)?;
    for (record, transfer) in records.iter_mut().zip(transfers) {
        *record = transfer.record()?;
    }
    Ok(records)
}

fn receive_records(
    records: [ReceivedHandle; MESSAGE_HANDLES],
    info: MessageInfo,
    handles: &mut [Option<Received>],
) -> Result<Message, AxiomError> {
    // All installed handles get owners even if another record is invalid.
    let owned = records.map(|record| {
        (record.handle != 0).then(|| handle_from(record.handle).map(OwnedHandle::adopt))
    });
    let received_count = info.handle_count as usize;
    if received_count > handles.len().min(MESSAGE_HANDLES) {
        return Err(AxiomError::InvalidArgument);
    }

    let mut staged = [const { None }; MESSAGE_HANDLES];
    for ((slot, record), owner) in staged
        .iter_mut()
        .zip(records)
        .zip(owned)
        .take(received_count)
    {
        *slot = Some(Received {
            handle: owner.ok_or(AxiomError::InvalidHandle)??,
            raw_kind: record.kind,
            raw_rights: record.rights,
        });
    }
    for (out, received) in handles.iter_mut().zip(staged).take(received_count) {
        *out = received;
    }
    Ok(Message {
        bytes: info.byte_count as usize,
        handles: info.handle_count as usize,
        sender_label: info.sender_label,
    })
}

/// Queries any handle the process holds, including a startup grant.
///
/// # Errors
///
/// `InvalidHandle` if the handle is stale.
pub fn handle_info(handle: Handle) -> Result<HandleInfo, AxiomError> {
    let mut info = channel::HandleInfo::default();
    syscall(
        numbers::HANDLE_INFO,
        [
            raw(handle),
            address_mut(core::slice::from_mut(&mut info)),
            0,
            0,
            0,
        ],
    )?;
    Ok(HandleInfo {
        raw_kind: info.kind,
        raw_rights: info.rights,
        label: info.label,
        max_bytes: info.max_bytes,
        max_handles: info.max_handles,
        peer_has_no_reader: info.flags & channel::PEER_HAS_NO_READER != 0,
    })
}

fn kind_from(raw: u32) -> Option<ObjectKind> {
    u8::try_from(raw).ok().and_then(ObjectKind::from_u8)
}

fn rights_from(raw: u32) -> Option<Rights> {
    u16::try_from(raw).ok().and_then(Rights::from_bits)
}
