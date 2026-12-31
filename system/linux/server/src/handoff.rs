use linux_core::lifecycle::{ProcessLabel, ThreadLabel};
use user_runtime::abi::{AxiomError, ObjectKind, Rights, conditions::Conditions};
use user_runtime::{Deadline, Message, OwnedHandle, Received, channel_receive, object_wait};

pub const PORT_OFFER: &[u8] = b"LP\x01";
pub const ACCEPTED: &[u8] = b"LA\x01";
pub const REJECTED: &[u8] = b"LR\x01";

/// The private launcher record, sent with the process and address space.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Handoff {
    pub process: ProcessLabel,
    pub thread: ThreadLabel,
    pub entry: u64,
    pub stack: u64,
}

impl Handoff {
    pub const SIZE: usize = 40;
    const HEADER: [u8; 8] = *b"LH\x01\0\0\0\0\0";

    pub fn encode(self) -> [u8; Self::SIZE] {
        let mut bytes = [0; Self::SIZE];
        let fields = [
            Self::HEADER,
            self.process.raw().to_le_bytes(),
            self.thread.raw().to_le_bytes(),
            self.entry.to_le_bytes(),
            self.stack.to_le_bytes(),
        ];
        for (out, field) in bytes.as_chunks_mut::<8>().0.iter_mut().zip(fields) {
            *out = field;
        }
        bytes
    }

    pub fn decode(bytes: &[u8]) -> Option<Self> {
        let ([header, process, thread, entry, stack], []) = bytes.as_chunks::<8>() else {
            return None;
        };
        if *header != Self::HEADER {
            return None;
        }
        Some(Self {
            process: ProcessLabel::new(u64::from_le_bytes(*process))?,
            thread: ThreadLabel::new(u64::from_le_bytes(*thread))?,
            entry: u64::from_le_bytes(*entry),
            stack: u64::from_le_bytes(*stack),
        })
    }

    pub(crate) fn validate(self, process: &Received, space: &Received) -> Result<Self, AxiomError> {
        if process.kind() != Some(ObjectKind::Process)
            || process.rights() != Some(Rights::READ | Rights::ADMIN)
            || self.process.raw() != process.handle.info()?.label
            || space.kind() != Some(ObjectKind::AddressSpace)
            || space.rights() != Some(Rights::READ | Rights::WRITE)
            || !self.stack.is_multiple_of(16)
        {
            return Err(AxiomError::InvalidArgument);
        }
        Ok(self)
    }
}

/// Receives a message after waiting at the same absolute deadline on each retry.
///
/// # Errors
///
/// Returns the native wait or receive error, including `PeerClosed` once
/// the writer is gone and the queue has been drained.
pub fn receive(
    channel: &OwnedHandle,
    (bytes, handles): (&mut [u8], &mut [Option<Received>]),
    deadline: Deadline,
) -> Result<Message, AxiomError> {
    loop {
        object_wait(channel.as_handle()?, Conditions::READABLE, deadline)?;
        match channel_receive(channel, bytes, handles) {
            Err(AxiomError::Busy) => continue,
            result => return result,
        }
    }
}
