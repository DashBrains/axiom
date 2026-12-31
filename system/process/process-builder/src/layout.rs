use abi::process::{HANDLE_SLOTS, STACK_TOP, stack_pointer};
use abi::start::{self, Role};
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

pub(crate) fn start_layout(
    roles: impl ExactSizeIterator<Item = (Role, u32)>,
    arguments: &[&[u8]],
) -> Result<RecordPlacement, Error> {
    let handles = roles.len();
    let length = start::encoded_len(handles, arguments)?;
    start::check_roles(roles)?;
    if handles > HANDLE_SLOTS {
        return Err(AxiomError::OutOfMemory.into());
    }

    let placement = if length <= start::MAX_SPAWN_LENGTH {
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
