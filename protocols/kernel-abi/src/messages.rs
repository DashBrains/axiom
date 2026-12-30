//! Wire records for the provisional message calls (ADR 0046).

use crate::{Handle, Rights};

/// Largest byte limit for a channel created by `channel_create`.
pub const MESSAGE_BYTES: usize = 8192;
/// Largest handle limit for a channel created by `channel_create`.
pub const MESSAGE_HANDLES: usize = 8;
/// In `HandleInfo::flags`, the peer of a new channel has no reader.
pub const PEER_HAS_NO_READER: u32 = 2;

#[repr(u32)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TransferOperation {
    Move = 0,
    Copy = 1,
    MoveLent = 2,
    CopyLent = 3,
}

impl TransferOperation {
    pub const fn from_raw(value: u32) -> Option<Self> {
        match value {
            0 => Some(Self::Move),
            1 => Some(Self::Copy),
            2 => Some(Self::MoveLent),
            3 => Some(Self::CopyLent),
            _ => None,
        }
    }

    pub const fn is_copy(self) -> bool {
        matches!(self, Self::Copy | Self::CopyLent)
    }

    pub const fn is_lent(self) -> bool {
        matches!(self, Self::MoveLent | Self::CopyLent)
    }
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct ChannelPair {
    pub first: u64,
    pub second: u64,
}

impl ChannelPair {
    pub const SIZE: usize = 16;

    pub fn encode(self) -> [u8; Self::SIZE] {
        let [first_low, first_high] = split(self.first);
        let [second_low, second_high] = split(self.second);
        encode([first_low, first_high, second_low, second_high])
    }
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct HandleTransfer {
    pub handle: u64,
    pub operation: u32,
    pub rights: u32,
}

impl HandleTransfer {
    pub const SIZE: usize = 16;

    pub const fn new(handle: Handle, operation: TransferOperation, rights: Rights) -> Self {
        Self {
            handle: handle.to_raw() as u64,
            operation: operation as u32,
            rights: rights.bits() as u32,
        }
    }

    pub fn encode(self) -> [u8; Self::SIZE] {
        let [low, high] = split(self.handle);
        encode([low, high, self.operation, self.rights])
    }

    pub fn decode(bytes: &[u8; Self::SIZE]) -> Self {
        let [low, high, operation, rights] = decode(bytes);
        Self {
            handle: join(low, high),
            operation,
            rights,
        }
    }
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct ReceivedHandle {
    pub handle: u64,
    pub kind: u32,
    pub rights: u32,
}

impl ReceivedHandle {
    pub const SIZE: usize = 16;

    pub fn encode(self) -> [u8; Self::SIZE] {
        let [low, high] = split(self.handle);
        encode([low, high, self.kind, self.rights])
    }
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct MessageInfo {
    pub byte_count: u32,
    pub handle_count: u32,
    pub sender_label: u64,
    pub reserved: [u64; 2],
}

impl MessageInfo {
    pub const SIZE: usize = 32;

    pub fn encode(self) -> [u8; Self::SIZE] {
        let [label_low, label_high] = split(self.sender_label);
        let [first, second] = self.reserved;
        let [first_low, first_high] = split(first);
        let [second_low, second_high] = split(second);
        encode([
            self.byte_count,
            self.handle_count,
            label_low,
            label_high,
            first_low,
            first_high,
            second_low,
            second_high,
        ])
    }
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct HandleInfo {
    pub kind: u32,
    pub rights: u32,
    pub label: u64,
    pub max_bytes: u32,
    pub max_handles: u32,
    pub flags: u32,
    pub reserved: u32,
}

impl HandleInfo {
    pub const SIZE: usize = 32;

    pub fn encode(self) -> [u8; Self::SIZE] {
        let [label_low, label_high] = split(self.label);
        encode([
            self.kind,
            self.rights,
            label_low,
            label_high,
            self.max_bytes,
            self.max_handles,
            self.flags,
            self.reserved,
        ])
    }
}

/// Arguments passed to `channel_call`. All addresses are in the caller.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct CallRequest {
    pub request_bytes: u64,
    pub request_handles: u64,
    pub reply_bytes: u64,
    pub reply_handles: u64,
    pub info: u64,
    pub request_length: u32,
    pub request_count: u32,
    pub reply_capacity: u32,
    pub reply_count: u32,
    pub flags: u32,
    pub reserved: u32,
}

impl CallRequest {
    pub const SIZE: usize = 64;

    pub fn encode(self) -> [u8; Self::SIZE] {
        let [a, b] = split(self.request_bytes);
        let [c, d] = split(self.request_handles);
        let [e, f] = split(self.reply_bytes);
        let [g, h] = split(self.reply_handles);
        let [i, j] = split(self.info);
        encode([
            a,
            b,
            c,
            d,
            e,
            f,
            g,
            h,
            i,
            j,
            self.request_length,
            self.request_count,
            self.reply_capacity,
            self.reply_count,
            self.flags,
            self.reserved,
        ])
    }

    pub fn decode(bytes: &[u8; Self::SIZE]) -> Self {
        let [
            a,
            b,
            c,
            d,
            e,
            f,
            g,
            h,
            i,
            j,
            request_length,
            request_count,
            reply_capacity,
            reply_count,
            flags,
            reserved,
        ] = decode(bytes);
        Self {
            request_bytes: join(a, b),
            request_handles: join(c, d),
            reply_bytes: join(e, f),
            reply_handles: join(g, h),
            info: join(i, j),
            request_length,
            request_count,
            reply_capacity,
            reply_count,
            flags,
            reserved,
        }
    }
}

fn split(value: u64) -> [u32; 2] {
    let (low, high) = crate::channel::split(value);
    [low, high]
}

const fn join(low: u32, high: u32) -> u64 {
    (high as u64) << 32 | low as u64
}

fn encode<const WORDS: usize, const BYTES: usize>(words: [u32; WORDS]) -> [u8; BYTES] {
    let mut bytes = [0; BYTES];
    let (slots, _) = bytes.as_chunks_mut::<4>();
    for (slot, word) in slots.iter_mut().zip(words) {
        *slot = word.to_le_bytes();
    }
    bytes
}

fn decode<const WORDS: usize, const BYTES: usize>(bytes: &[u8; BYTES]) -> [u32; WORDS] {
    let mut words = [0; WORDS];
    let (slots, _) = bytes.as_chunks::<4>();
    for (word, slot) in words.iter_mut().zip(slots) {
        *word = u32::from_le_bytes(*slot);
    }
    words
}

const _: () = {
    assert!(size_of::<CallRequest>() == CallRequest::SIZE);
    assert!(size_of::<ChannelPair>() == ChannelPair::SIZE);
    assert!(size_of::<HandleTransfer>() == HandleTransfer::SIZE);
    assert!(size_of::<ReceivedHandle>() == ReceivedHandle::SIZE);
    assert!(size_of::<MessageInfo>() == MessageInfo::SIZE);
    assert!(size_of::<HandleInfo>() == HandleInfo::SIZE);
};

#[cfg(test)]
mod tests {
    use core::mem::offset_of;

    use super::*;

    #[test]
    fn call_request_layout_is_fixed() {
        assert_eq!(size_of::<CallRequest>(), CallRequest::SIZE);
        assert_eq!(
            [
                offset_of!(CallRequest, request_bytes),
                offset_of!(CallRequest, request_handles),
                offset_of!(CallRequest, reply_bytes),
                offset_of!(CallRequest, reply_handles),
                offset_of!(CallRequest, info),
                offset_of!(CallRequest, request_length),
                offset_of!(CallRequest, request_count),
                offset_of!(CallRequest, reply_capacity),
                offset_of!(CallRequest, reply_count),
                offset_of!(CallRequest, flags),
                offset_of!(CallRequest, reserved),
            ],
            [0, 8, 16, 24, 32, 40, 44, 48, 52, 56, 60]
        );
        let bytes = core::array::from_fn(|i| u8::try_from(i).unwrap());
        let request = CallRequest::decode(&bytes);
        assert_eq!(request.reply_handles, 0x1f1e_1d1c_1b1a_1918);
        assert_eq!(request.reply_count, 0x3736_3534);
        assert_eq!(request.encode(), bytes);
    }

    #[test]
    fn record_field_offsets_are_fixed() {
        assert_eq!(
            [
                offset_of!(ChannelPair, first),
                offset_of!(ChannelPair, second),
            ],
            [0, 8],
        );
        assert_eq!(
            [
                offset_of!(HandleTransfer, handle),
                offset_of!(HandleTransfer, operation),
                offset_of!(HandleTransfer, rights),
            ],
            [0, 8, 12],
        );
        assert_eq!(
            [
                offset_of!(ReceivedHandle, handle),
                offset_of!(ReceivedHandle, kind),
                offset_of!(ReceivedHandle, rights),
            ],
            [0, 8, 12],
        );
        assert_eq!(
            [
                offset_of!(MessageInfo, byte_count),
                offset_of!(MessageInfo, handle_count),
                offset_of!(MessageInfo, sender_label),
                offset_of!(MessageInfo, reserved),
            ],
            [0, 4, 8, 16],
        );
        assert_eq!(
            [
                offset_of!(HandleInfo, kind),
                offset_of!(HandleInfo, rights),
                offset_of!(HandleInfo, label),
                offset_of!(HandleInfo, max_bytes),
                offset_of!(HandleInfo, max_handles),
                offset_of!(HandleInfo, flags),
                offset_of!(HandleInfo, reserved),
            ],
            [0, 4, 8, 16, 20, 24, 28],
        );
    }

    #[test]
    fn pair_and_received_handle_encode_in_wire_order() {
        let pair = ChannelPair {
            first: 0x0807_0605_0403_0201,
            second: 0x100f_0e0d_0c0b_0a09,
        };
        assert_eq!(
            pair.encode(),
            [1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16]
        );
        let received = ReceivedHandle {
            handle: 0x0807_0605_0403_0201,
            kind: 4,
            rights: 0x21,
        };
        assert_eq!(
            received.encode(),
            [1, 2, 3, 4, 5, 6, 7, 8, 4, 0, 0, 0, 33, 0, 0, 0]
        );
    }

    #[test]
    fn transfer_record_keeps_a_wide_handle_and_raw_fields() {
        let wire = [1, 2, 3, 4, 5, 6, 7, 8, 3, 0, 0, 0, 33, 0, 0, 0];
        let record = HandleTransfer::decode(&wire);
        assert_eq!(record.handle, 0x0807_0605_0403_0201);
        assert_eq!(
            TransferOperation::from_raw(record.operation),
            Some(TransferOperation::CopyLent)
        );
        assert_eq!(
            record.rights,
            u32::from((Rights::READ | Rights::TRANSFER).bits())
        );
        assert_eq!(record.encode(), wire);
    }

    #[test]
    fn header_records_have_fixed_offsets() {
        let info = MessageInfo {
            byte_count: 8192,
            handle_count: 8,
            sender_label: 0x0807_0605_0403_0201,
            reserved: [0; 2],
        };
        assert_eq!(
            info.encode(),
            [
                0, 32, 0, 0, 8, 0, 0, 0, 1, 2, 3, 4, 5, 6, 7, 8, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
                0, 0, 0, 0, 0
            ],
        );
        let info = HandleInfo {
            kind: 2,
            rights: 43,
            max_bytes: 8192,
            max_handles: 8,
            flags: PEER_HAS_NO_READER,
            ..HandleInfo::default()
        };
        assert_eq!(
            info.encode(),
            [
                2, 0, 0, 0, 43, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 32, 0, 0, 8, 0, 0, 0, 2, 0, 0,
                0, 0, 0, 0, 0
            ],
        );
    }
}
