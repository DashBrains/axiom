//! Owned handles and typed operations for the message ABI.

use abi::channel::{
    self, ChannelPair, HandleTransfer, MESSAGE_HANDLES, MessageInfo, ReceivedHandle,
    TransferOperation,
};
use abi::{AxiomError, Handle, ObjectKind, Rights, syscall as numbers};

use crate::{
    address, address_mut, close, close_quietly, duplicate, handle_from, raw, syscall, syscall_six,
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
        handle_info(self.live()?)
    }

    /// Duplicates this handle with the requested rights.
    ///
    /// # Errors
    ///
    /// The errors of [`duplicate`], or `InvalidHandle` after a move.
    pub fn duplicate(&self, rights: Rights) -> Result<Self, AxiomError> {
        duplicate(self.live()?, rights).map(Self::adopt)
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
        Ok(channel::WaitEntry::new(self.live()?, condition))
    }

    fn live(&self) -> Result<Handle, AxiomError> {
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
        Ok(HandleTransfer::new(owner.live()?, operation, rights))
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
    pub kind: ObjectKind,
    pub rights: Rights,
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
    pub kind: ObjectKind,
    pub rights: Rights,
    pub label: u64,
    pub max_bytes: u32,
    pub max_handles: u32,
    pub peer_has_no_reader: bool,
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
    Ok((
        OwnedHandle::adopt(handle_from(pair.first)?),
        OwnedHandle::adopt(handle_from(pair.second)?),
    ))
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
    let endpoint = endpoint.live()?;
    let mut records = [HandleTransfer::default(); MESSAGE_HANDLES];
    let records = records
        .get_mut(..transfers.len())
        .ok_or(AxiomError::InvalidArgument)?;
    for (record, transfer) in records.iter_mut().zip(transfers.iter()) {
        *record = transfer.record()?;
    }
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
    let endpoint = endpoint.live()?;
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
    for (record, out) in records
        .into_iter()
        .zip(handles)
        .take(info.handle_count as usize)
    {
        *out = Some(Received {
            handle: OwnedHandle::adopt(handle_from(record.handle)?),
            kind: kind_from(record.kind)?,
            rights: rights_from(record.rights)?,
        });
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
        kind: kind_from(info.kind)?,
        rights: rights_from(info.rights)?,
        label: info.label,
        max_bytes: info.max_bytes,
        max_handles: info.max_handles,
        peer_has_no_reader: info.flags & channel::PEER_HAS_NO_READER != 0,
    })
}

fn kind_from(raw: u32) -> Result<ObjectKind, AxiomError> {
    u8::try_from(raw)
        .ok()
        .and_then(ObjectKind::from_u8)
        .ok_or(AxiomError::InvalidArgument)
}

fn rights_from(raw: u32) -> Result<Rights, AxiomError> {
    u16::try_from(raw)
        .ok()
        .and_then(Rights::from_bits)
        .ok_or(AxiomError::InvalidArgument)
}
