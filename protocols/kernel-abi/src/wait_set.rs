//! Wait sets: one wait for many objects (ADR 0061). They are provisional.
//!
//! An entry names an object of the process and the
//! [`Conditions`](crate::conditions::Conditions) to watch. A wait reports the
//! entries for which one of them holds, and reports them again for as long as it
//! holds. Nothing is lost if a program handles only a part of its events.

use crate::Rights;
use crate::record::{Reader, Writer};

/// The most entries of one set.
pub const MAX_CAPACITY: u16 = 1024;
/// The most entries that all sets of one process have room for.
pub const PROCESS_ENTRIES: u16 = 2048;
/// The most entries that one process has for one object, in all its sets.
pub const OBJECT_ENTRIES: usize = 4;
/// The most events that one wait returns.
pub const MAX_EVENTS: usize = 64;

/// [`SetEntry::flags`]: the entry is paused after one report, until a change arms
/// it again.
pub const ONCE: u32 = 1;

/// Rights of the handle that `wait_set_create` returns: `READ` to wait, and `WRITE`
/// to add, change, and remove entries. `TRANSFER` is missing, because the entries
/// name handles of one process.
pub const RIGHTS: Rights = Rights::READ.union(Rights::WRITE).union(Rights::DUPLICATE);

/// What `wait_set_add` and `wait_set_change` read.
#[repr(C)]
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub struct SetEntry {
    /// The object to watch.
    pub handle: u64,
    /// Any value. Each event of the entry has it.
    pub key: u64,
    /// The conditions to watch. 0 pauses the entry.
    pub conditions: u32,
    /// 0 or [`ONCE`].
    pub flags: u32,
    /// 0.
    pub deadline: u64,
    /// 0.
    pub period: u64,
    /// 0.
    pub reserved: u64,
}

impl SetEntry {
    pub const SIZE: usize = 48;

    pub fn encode(self) -> [u8; Self::SIZE] {
        let mut record = Writer::new();
        record.long(self.handle);
        record.long(self.key);
        record.word(self.conditions);
        record.word(self.flags);
        record.long(self.deadline);
        record.long(self.period);
        record.long(self.reserved);
        record.finish()
    }

    pub fn decode(bytes: &[u8; Self::SIZE]) -> Self {
        let mut record = Reader::new(bytes);
        Self {
            handle: record.long(),
            key: record.long(),
            conditions: record.word(),
            flags: record.word(),
            deadline: record.long(),
            period: record.long(),
            reserved: record.long(),
        }
    }
}

/// What `wait_set_wait` writes for each entry that it reports.
#[repr(C)]
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub struct SetEvent {
    /// The key of the entry.
    pub key: u64,
    /// The number of the entry.
    pub entry: u64,
    /// The watched conditions that hold.
    pub conditions: u32,
    /// 0.
    pub flags: u32,
    /// 0.
    pub value: u64,
}

impl SetEvent {
    pub const SIZE: usize = 32;

    pub fn encode(self) -> [u8; Self::SIZE] {
        let mut record = Writer::new();
        record.long(self.key);
        record.long(self.entry);
        record.word(self.conditions);
        record.word(self.flags);
        record.long(self.value);
        record.finish()
    }

    pub fn decode(bytes: &[u8; Self::SIZE]) -> Self {
        let mut record = Reader::new(bytes);
        Self {
            key: record.long(),
            entry: record.long(),
            conditions: record.word(),
            flags: record.word(),
            value: record.long(),
        }
    }
}

#[cfg(test)]
mod tests {
    use core::mem::offset_of;

    use super::*;

    fn counting<const N: usize>() -> [u8; N] {
        core::array::from_fn(|at| u8::try_from(at + 1).expect("a small offset"))
    }

    #[test]
    fn the_entry_record_has_a_fixed_layout() {
        assert_eq!(size_of::<SetEntry>(), SetEntry::SIZE);
        assert_eq!(
            [
                offset_of!(SetEntry, handle),
                offset_of!(SetEntry, key),
                offset_of!(SetEntry, conditions),
                offset_of!(SetEntry, flags),
                offset_of!(SetEntry, deadline),
                offset_of!(SetEntry, period),
                offset_of!(SetEntry, reserved),
            ],
            [0, 8, 16, 20, 24, 32, 40]
        );

        let entry = SetEntry {
            handle: 0x0807_0605_0403_0201,
            key: 0x100F_0E0D_0C0B_0A09,
            conditions: 0x1413_1211,
            flags: 0x1817_1615,
            deadline: 0x201F_1E1D_1C1B_1A19,
            period: 0x2827_2625_2423_2221,
            reserved: 0x302F_2E2D_2C2B_2A29,
        };
        assert_eq!(entry.encode(), counting());
        assert_eq!(SetEntry::decode(&counting()), entry);
    }

    #[test]
    fn the_event_record_has_a_fixed_layout() {
        assert_eq!(size_of::<SetEvent>(), SetEvent::SIZE);
        assert_eq!(
            [
                offset_of!(SetEvent, key),
                offset_of!(SetEvent, entry),
                offset_of!(SetEvent, conditions),
                offset_of!(SetEvent, flags),
                offset_of!(SetEvent, value),
            ],
            [0, 8, 16, 20, 24]
        );

        let event = SetEvent {
            key: 0x0807_0605_0403_0201,
            entry: 0x100F_0E0D_0C0B_0A09,
            conditions: 0x1413_1211,
            flags: 0x1817_1615,
            value: 0x201F_1E1D_1C1B_1A19,
        };
        assert_eq!(event.encode(), counting());
        assert_eq!(SetEvent::decode(&counting()), event);
    }

    #[test]
    fn the_limits_are_fixed() {
        assert_eq!([MAX_CAPACITY, PROCESS_ENTRIES], [1024, 2048]);
        assert_eq!([OBJECT_ENTRIES, MAX_EVENTS], [4, 64]);
        assert_eq!(ONCE, 1);
        assert_eq!(RIGHTS.bits(), 0b1011);
    }
}
