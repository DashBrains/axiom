//! The record of `thread_wait` (ADR 0059). What starts a thread depends on the
//! architecture, so that record is in [`crate::arch`].

use crate::Rights;

/// Rights of the handles that `thread_create` and `thread_self` return: `READ`
/// to wait for its end, `ADMIN` to start it, and `DUPLICATE` to copy. No call
/// needs `WRITE` yet. No message can carry a thread, so `TRANSFER` is missing.
pub const RIGHTS: Rights = Rights::READ
    .union(Rights::WRITE)
    .union(Rights::ADMIN)
    .union(Rights::DUPLICATE);

/// How a thread ended.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ThreadExit {
    /// It called `thread_exit`, or `exit`, with this code.
    Exited(u64),
    /// It faulted, and nobody handled the fault.
    Faulted,
    /// Its process ended for another reason, or nobody can start it any more.
    WithProcess,
}

impl ThreadExit {
    /// The code at 0, which is 0 except after `thread_exit` and `exit`, the
    /// reason at 8 as `u32`, and 0 as `u32` at 12.
    pub const SIZE: usize = 16;

    const EXITED: u32 = 1;
    const FAULTED: u32 = 2;
    const WITH_PROCESS: u32 = 3;

    pub fn encode(self) -> [u8; Self::SIZE] {
        let (code, reason) = match self {
            Self::Exited(code) => (code, Self::EXITED),
            Self::Faulted => (0, Self::FAULTED),
            Self::WithProcess => (0, Self::WITH_PROCESS),
        };

        let mut bytes = [0; Self::SIZE];
        bytes[..8].copy_from_slice(&code.to_le_bytes());
        bytes[8..12].copy_from_slice(&reason.to_le_bytes());
        bytes
    }

    /// `None` for a record that no kernel of this version writes.
    pub fn decode(bytes: &[u8; Self::SIZE]) -> Option<Self> {
        let (words, _) = bytes.as_chunks::<4>();
        let [low, high, reason, reserved] = words else {
            return None;
        };
        let code = u64::from(u32::from_le_bytes(*high)) << 32 | u64::from(u32::from_le_bytes(*low));

        match (u32::from_le_bytes(*reason), code, *reserved) {
            (Self::EXITED, code, [0, 0, 0, 0]) => Some(Self::Exited(code)),
            (Self::FAULTED, 0, [0, 0, 0, 0]) => Some(Self::Faulted),
            (Self::WITH_PROCESS, 0, [0, 0, 0, 0]) => Some(Self::WithProcess),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_exit_record_has_a_fixed_layout() {
        let exited = ThreadExit::Exited(0x0807_0605_0403_0201).encode();
        assert_eq!(exited, [1, 2, 3, 4, 5, 6, 7, 8, 1, 0, 0, 0, 0, 0, 0, 0]);
        let faulted = [0, 0, 0, 0, 0, 0, 0, 0, 2, 0, 0, 0, 0, 0, 0, 0];
        assert_eq!(ThreadExit::Faulted.encode(), faulted);
        let with_process = [0, 0, 0, 0, 0, 0, 0, 0, 3, 0, 0, 0, 0, 0, 0, 0];
        assert_eq!(ThreadExit::WithProcess.encode(), with_process);

        for exit in [
            ThreadExit::Exited(0),
            ThreadExit::Exited(u64::MAX),
            ThreadExit::Faulted,
            ThreadExit::WithProcess,
        ] {
            assert_eq!(ThreadExit::decode(&exit.encode()), Some(exit));
        }
    }

    #[test]
    fn a_record_that_no_kernel_writes_does_not_decode() {
        let faulted = ThreadExit::Faulted.encode();
        for (at, value) in [(0, 1), (7, 1), (8, 0), (8, 4), (9, 1), (12, 1), (15, 1)] {
            let mut bytes = faulted;
            bytes[at] = value;
            assert_eq!(ThreadExit::decode(&bytes), None, "{value} at {at}");
        }
    }
}
