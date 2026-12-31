use abi::process::{STACK_TOP, stack_pointer};
use abi::start;
use abi::{AxiomError, user};

use crate::Error;

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum RecordPlacement {
    Stack { pointer: u64 },
    Separate { size: u64 },
}

impl RecordPlacement {
    pub(crate) const fn stack(&self) -> u64 {
        match *self {
            Self::Stack { pointer } => pointer,
            Self::Separate { .. } => STACK_TOP,
        }
    }
}

/// Keep small records within 384 bytes of the top of the stack. This covers
/// ordinary launches while keeping the full stack available for larger records.
const STACK_RECORD_BYTES: usize = 384;

pub(crate) fn start_layout(handles: usize, arguments: &[&[u8]]) -> Result<RecordPlacement, Error> {
    let length = start::encoded_len(handles, arguments)?;

    let placement = if length <= STACK_RECORD_BYTES {
        RecordPlacement::Stack {
            pointer: stack_pointer(length as u64).ok_or(AxiomError::InvalidArgument)?,
        }
    } else {
        RecordPlacement::Separate {
            size: (length as u64).next_multiple_of(user::PAGE_SIZE),
        }
    };
    Ok(placement)
}
