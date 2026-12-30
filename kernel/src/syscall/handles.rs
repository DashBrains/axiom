//! `close` and `duplicate` on the caller's own handle table.

use abi::{AxiomError, Rights};
use object_arena::ObjectId;

use super::{check_rights, user_handle, with_own_handles};
use crate::objects::{self, arena_error, undo_insert};
use crate::{process, scheduler};

/// `close(handle)`: closes a handle in the caller's table and drops its
/// reference. A call of the process that waits for a page checks its handles
/// again.
pub(crate) fn close(process: ObjectId, handle: u64) -> Result<(), AxiomError> {
    let handle = user_handle(handle)?;
    let object = with_own_handles(process, |arena, handles| {
        let object = handles.close(handle)?;
        scheduler::wake_page_waiters(process::address_space(arena, process)?.root());
        Ok(object)
    })?;
    objects::release(&[object]);
    Ok(())
}

/// `duplicate(handle, rights)`: a new handle with a subset of the rights
/// (the source must hold `DUPLICATE`; H4). Returns the new handle.
pub(super) fn duplicate(process: ObjectId, handle: u64, rights: u64) -> Result<u64, AxiomError> {
    let handle = user_handle(handle)?;
    let rights = u16::try_from(rights)
        .ok()
        .and_then(Rights::from_bits)
        .ok_or(AxiomError::InvalidArgument)?;
    with_own_handles(process, |arena, handles| {
        check_rights(arena, process, rights)?;
        let (_, held, object) = handles.resolve(handle)?;
        let rights = process::copied_rights(process::version(arena, process)?, held, rights);
        let copy = handles.duplicate(handle, rights)?;
        if let Err(error) = arena.retain(object) {
            undo_insert(handles, copy);
            return Err(arena_error(error));
        }
        Ok(u64::from(copy.to_raw()))
    })
}
