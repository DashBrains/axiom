//! Waits for the conditions of one object (ADR 0061). The call is provisional:
//! a program that uses it runs only on a kernel of the ABI version it was built
//! for.

use abi::conditions::Conditions;
use abi::{AxiomError, Handle, syscall as numbers};

use crate::{Deadline, raw, syscall};

/// Blocks until one of the `conditions` of the object holds, and returns all of
/// them that hold. Each condition needs its own right, see [`Conditions`].
///
/// A condition is a hint. The next call can still find that another thread was
/// faster.
///
/// # Errors
///
/// `TimedOut` if none holds at the deadline, `WrongKind` for an object without
/// conditions, `Unsupported` for a condition that the object does not have, and
/// `InvalidArgument` for the calling thread itself.
pub fn object_wait(
    object: Handle,
    conditions: Conditions,
    deadline: Deadline,
) -> Result<Conditions, AxiomError> {
    let found = syscall(
        numbers::OBJECT_WAIT,
        [
            raw(object),
            conditions.bits().into(),
            deadline.to_raw(),
            0,
            0,
        ],
    )?;

    u32::try_from(found)
        .ok()
        .and_then(Conditions::from_bits)
        .ok_or(AxiomError::InvalidArgument)
}
