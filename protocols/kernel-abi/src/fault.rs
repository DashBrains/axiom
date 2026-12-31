//! Fault ports and their wire records (ADR 0050).

use crate::record::{Reader, Writer};

pub const EVENT_FAULT: u32 = 1;
pub const EVENT_SYSCALL: u32 = 2;
pub const EVENT_START: u32 = 3;
pub const EVENT_STOPPED: u32 = 4;
pub const ADDRESS_VALID: u32 = 1;
pub const PROCESS_FOREIGN: u32 = 2;
pub const SATISFIES_REQUEST: u32 = 4;
pub const SYSCALL_INSTRUCTION: u64 = 0;
pub const SYSCALL_INT80: u64 = 1;
pub const RESUME: u32 = 1;
pub const PASS: u32 = 2;
pub const END_THREAD: u32 = 3;
/// The largest transfer through a fault ticket, in bytes.
pub const MAX_MEMORY_COPY: u32 = 8192;

/// A fault reported to the receiver of a port. A ticket names just this delivery.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct FaultReport {
    pub ticket: u64,
    pub process: u64,
    pub thread: u64,
    pub address: u64,
    pub instruction: u64,
    pub detail: u64,
    pub event: u32,
    pub class: u32,
    pub cause: u32,
    pub access: u32,
    pub flags: u32,
    pub reserved: u32,
}

const _: () = assert!(size_of::<FaultReport>() == FaultReport::SIZE);

impl FaultReport {
    pub const SIZE: usize = 72;

    pub fn encode(self) -> [u8; Self::SIZE] {
        let mut record = Writer::new();
        record.long(self.ticket);
        record.long(self.process);
        record.long(self.thread);
        record.long(self.address);
        record.long(self.instruction);
        record.long(self.detail);
        record.word(self.event);
        record.word(self.class);
        record.word(self.cause);
        record.word(self.access);
        record.word(self.flags);
        record.word(0);
        record.finish()
    }

    pub fn decode(bytes: &[u8; Self::SIZE]) -> Self {
        let mut record = Reader::new(bytes);
        Self {
            ticket: record.long(),
            process: record.long(),
            thread: record.long(),
            address: record.long(),
            instruction: record.long(),
            detail: record.long(),
            event: record.word(),
            class: record.word(),
            cause: record.word(),
            access: record.word(),
            flags: record.word(),
            reserved: 0,
        }
    }
}

/// The answer to one delivery. `registers` and `size` are both zero to
/// preserve the registers. Only a resume can supply replacement registers.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct FaultAnswer {
    pub ticket: u64,
    pub registers: u64,
    pub size: u32,
    pub action: u32,
    pub reserved: u64,
}

const _: () = assert!(size_of::<FaultAnswer>() == FaultAnswer::SIZE);

impl FaultAnswer {
    pub const SIZE: usize = 32;

    pub fn encode(self) -> [u8; Self::SIZE] {
        let mut record = Writer::new();
        record.long(self.ticket);
        record.long(self.registers);
        record.word(self.size);
        record.word(self.action);
        record.long(self.reserved);
        record.finish()
    }

    pub fn decode(bytes: &[u8; Self::SIZE]) -> Self {
        let mut record = Reader::new(bytes);
        Self {
            ticket: record.long(),
            registers: record.long(),
            size: record.word(),
            action: record.word(),
            reserved: record.long(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn report_wire_layout_and_reserved_output() {
        let report = FaultReport {
            ticket: 0x0807_0605_0403_0201,
            process: 0x100f_0e0d_0c0b_0a09,
            thread: 0x1817_1615_1413_1211,
            address: 0x201f_1e1d_1c1b_1a19,
            instruction: 0x2827_2625_2423_2221,
            detail: 0x302f_2e2d_2c2b_2a29,
            event: 0x3433_3231,
            class: 0x3837_3635,
            cause: 0x3c3b_3a39,
            access: 0x403f_3e3d,
            flags: 0x4443_4241,
            reserved: 0,
        };
        let mut bytes = report.encode();
        assert!(bytes[..68].iter().copied().eq(1..=68));
        assert_eq!(bytes[68..], [0; 4]);
        bytes[68..].fill(0xff);
        assert_eq!(FaultReport::decode(&bytes), report);
    }

    #[test]
    fn answer_wire_layout_and_reserved_input() {
        let answer = FaultAnswer {
            ticket: 0x0807_0605_0403_0201,
            registers: 0x100f_0e0d_0c0b_0a09,
            size: 0x1413_1211,
            action: 0x1817_1615,
            reserved: 0x201f_1e1d_1c1b_1a19,
        };
        let bytes = answer.encode();
        assert!(bytes.into_iter().eq(1..=32));
        assert_eq!(FaultAnswer::decode(&bytes), answer);
    }
}
