//! `close` and `duplicate` on the caller's own handle table.

use abi::{AxiomError, Rights};
use handle_table::Access;
use object_arena::ObjectId;

use super::{check_rights, user_handle, with_handle_effect, with_own_handles};
use crate::objects::wait::{self, CallError};
use crate::objects::{self, Ending, TakeHandle, arena_error, undo_insert, wait_set};
use crate::{ipc, process};

/// `close(handle)`: closes a handle in the caller's table and drops its
/// reference. The calls of the process that wait check their handles again.
///
/// If it was the last handle to a process, that process is killed, and the call
/// returns when it is gone, with every process whose last handle went with it. If
/// it was the last handle to a wait set, no object has an entry of it any more.
/// If it was the last handle to a device, the call confirms port withdrawal.
pub(crate) fn close(process: ObjectId, handle: u64) -> Result<(), CallError> {
    let handle = user_handle(handle)?;
    #[cfg(feature = "test-smp-ipc")]
    crate::tests::smp_ipc::peer_before_objects();
    let released = with_handle_effect(
        process,
        |arena, state| {
            objects::take_handle(
                arena,
                &mut state.handles,
                (handle, Some((process, &state.local)), TakeHandle::Close),
            )
        },
        |arena, reference| {
            let released = objects::release_taken(arena, reference, Some(process));
            process::with_handle_state(arena, process, |arena, state| {
                process::handles_changed(arena, process, (&state.handles, &mut state.local));
                Ok::<_, AxiomError>(())
            })
            .unwrap_or_else(|_| panic!("the closing caller lost its process"));
            Ok(released)
        },
    )?;
    #[cfg(feature = "thread-hooks")]
    crate::tests::hooks::after_round();

    match released.finish() {
        Some(Ending::Process(ending)) => wait::until_gone(ending),
        Some(Ending::WaitSet(set)) => wait_set::finish_closed(set),
        Some(Ending::DevicePorts(ports)) => {
            ports.complete();
            Ok(())
        }
        None => Ok(()),
    }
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
        let version = check_rights(rights)?;
        let (kind, held, object) = handles.resolve(handle)?;
        let rights = process::copied_rights(version, held, rights);
        objects::check_copy(arena, object, rights)?;
        if !held.contains(Rights::DUPLICATE | rights) {
            return Err(AxiomError::AccessDenied);
        }
        let access = Access::new(kind, rights);
        handles.ensure(arena, 1)?;
        let copy = handles.insert(access, object)?;
        if let Err(error) = arena.retain(object) {
            undo_insert(handles, copy);
            return Err(arena_error(error));
        }
        ipc::add_copy(arena, (object, rights), ipc::ReferencePlace::Table);
        Ok(u64::from(copy.to_raw()))
    })
}
