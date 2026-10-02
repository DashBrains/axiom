//! Channel syscalls (M17; ADR 0020): `channel`, `send`, and `receive`.
//!
//! Each validates in the usual order (U6): handles through the caller's own
//! table (slot, generation, kind, rights), then counts and lengths, then
//! user memory, and only then changes anything. A refused `send` queues
//! nothing and takes no reference; a refused `receive` leaves the message
//! queued and the caller's table as it was.

use abi::channel::{ENDPOINT_RIGHTS, MAX_BYTES, MAX_HANDLES};
use abi::process::Grant;
use abi::{AxiomError, Handle, ObjectKind, Rights};
use object_arena::ObjectId;

use super::{check_user_range, user_handle, with_own_handles};
use crate::arch::ring3;
use crate::ipc::{self, Message, Transfer};
use crate::objects::{Object, arena_error};
use crate::scheduler::{self, Block};

/// `channel()`: both handles in one value, the first in the low half.
pub(crate) fn channel(caller: ObjectId) -> Result<u64, AxiomError> {
    with_own_handles(caller, |arena, handles| {
        let (first, second) = ipc::create_pair(arena)?;
        // Neither endpoint was ever shared: dropping them here frees only
        // their (empty) queues.
        let undo =
            |arena: &mut object_arena::Arena<Object, { crate::objects::OBJECT_CAPACITY }>| {
                let _ = arena.release(first);
                let _ = arena.release(second);
            };
        let a = match handles.insert(ObjectKind::Channel, ENDPOINT_RIGHTS, first) {
            Ok(handle) => handle,
            Err(error) => {
                undo(arena);
                return Err(error);
            }
        };
        match handles.insert(ObjectKind::Channel, ENDPOINT_RIGHTS, second) {
            Ok(b) => Ok(u64::from(a.to_raw()) | (u64::from(b.to_raw()) << 32)),
            Err(error) => {
                let _ = handles.close(a);
                undo(arena);
                Err(error)
            }
        }
    })
}

/// `send(endpoint, pointer, length, grants, grant_count)`.
pub(crate) fn send(
    caller: ObjectId,
    endpoint: u64,
    pointer: u64,
    length: u64,
    grants_pointer: u64,
    grant_count: u64,
) -> Result<u64, AxiomError> {
    let endpoint = user_handle(endpoint)?;
    with_own_handles(caller, |_, handles| {
        handles.get(endpoint, ObjectKind::Channel, Rights::WRITE)
    })?;
    let length = usize::try_from(length)
        .ok()
        .filter(|&length| length <= MAX_BYTES)
        .ok_or(AxiomError::InvalidArgument)?;
    let count = usize::try_from(grant_count)
        .ok()
        .filter(|&count| count <= MAX_HANDLES)
        .ok_or(AxiomError::InvalidArgument)?;
    if length > 0 {
        check_user_range(pointer, length as u64, false)?;
    }
    let records_length = count * Grant::SIZE;
    if records_length > 0 {
        check_user_range(grants_pointer, records_length as u64, false)?;
    }
    let mut bytes = [0u8; MAX_BYTES];
    let bytes = bytes.get_mut(..length).ok_or(AxiomError::InvalidArgument)?;
    let mut records = [0u8; MAX_HANDLES * Grant::SIZE];
    let records = records
        .get_mut(..records_length)
        .ok_or(AxiomError::InvalidArgument)?;
    // SAFETY: both ranges were checked above to lie in the user window and
    // be mapped user-readable in the caller's address space, which stays
    // active and mapped for this syscall (U6, U7).
    unsafe {
        ring3::copy_from_user(pointer, bytes);
        ring3::copy_from_user(grants_pointer, records);
    }
    let mut grants = [None; MAX_HANDLES];
    let (records, _) = records.as_chunks::<{ Grant::SIZE }>();
    for (record, grant) in records.iter().zip(grants.iter_mut()) {
        *grant = Some(Grant::decode(record).ok_or(AxiomError::InvalidArgument)?);
    }

    with_own_handles(caller, |arena, handles| {
        let id = handles.get(endpoint, ObjectKind::Channel, Rights::WRITE)?;
        let peer = match arena.get(id).map_err(arena_error)? {
            Object::Channel(endpoint) => endpoint.peer(),
            _ => return Err(AxiomError::WrongKind),
        };
        // Every handle is checked before any reference is taken.
        let mut transfers = [Transfer::default(); MAX_HANDLES];
        for (grant, transfer) in grants.iter().flatten().zip(transfers.iter_mut()) {
            let (kind, held, object) = handles.resolve(grant.handle)?;
            if kind == ObjectKind::Channel {
                // An endpoint in a queue could keep its own channel alive.
                return Err(AxiomError::WrongKind);
            }
            if !held.contains(Rights::DUPLICATE) || !held.contains(grant.rights) {
                return Err(AxiomError::AccessDenied);
            }
            *transfer = Transfer {
                id: object,
                kind,
                rights: grant.rights,
            };
        }
        let transfers = transfers.get(..count).ok_or(AxiomError::InvalidArgument)?;
        match arena.get(peer) {
            Ok(Object::Channel(peer)) if peer.queue().is_full() => return Err(AxiomError::Busy),
            Ok(Object::Channel(_)) => {}
            _ => return Err(AxiomError::PeerClosed),
        }
        for (taken, transfer) in transfers.iter().enumerate() {
            if let Err(error) = arena.retain(transfer.id) {
                // Give back the references taken so far; each object still
                // has the sender's, so none is destroyed.
                for earlier in transfers.iter().take(taken) {
                    let _ = arena.release(earlier.id);
                }
                return Err(arena_error(error));
            }
        }
        match arena.get_mut(peer) {
            Ok(Object::Channel(peer)) => {
                // Lengths and room were checked above, so this succeeds.
                if peer.queue_mut().push(bytes, transfers).is_err() {
                    return Err(AxiomError::Busy);
                }
                peer.wake();
                Ok(0)
            }
            _ => Err(AxiomError::PeerClosed),
        }
    })
}

/// `receive(endpoint, pointer, length, handles, handle_count)`.
pub(crate) fn receive(
    caller: ObjectId,
    endpoint: u64,
    pointer: u64,
    length: u64,
    handles_pointer: u64,
    handle_count: u64,
) -> Result<u64, AxiomError> {
    let endpoint = user_handle(endpoint)?;
    with_own_handles(caller, |_, handles| {
        handles.get(endpoint, ObjectKind::Channel, Rights::READ)
    })?;
    let count = usize::try_from(handle_count)
        .ok()
        .filter(|&count| count <= MAX_HANDLES)
        .ok_or(AxiomError::InvalidArgument)?;
    if length > 0 {
        check_user_range(pointer, length, true)?;
    }
    let handles_length = (count * 4) as u64;
    if handles_length > 0 {
        check_user_range(handles_pointer, handles_length, true)?;
    }
    let length = usize::try_from(length).map_err(|_| AxiomError::InvalidArgument)?;
    let slot = scheduler::current_slot();
    loop {
        let taken = with_own_handles(caller, |arena, handles| {
            let id = handles.get(endpoint, ObjectKind::Channel, Rights::READ)?;
            let (peer, front) = match arena.get(id).map_err(arena_error)? {
                Object::Channel(endpoint) => (endpoint.peer(), endpoint.queue().front().copied()),
                _ => return Err(AxiomError::WrongKind),
            };
            let Some(message) = front else {
                if !ipc::is_live(arena, peer) {
                    return Err(AxiomError::PeerClosed);
                }
                scheduler::prepare_message_wait();
                if let Ok(Object::Channel(endpoint)) = arena.get_mut(id) {
                    endpoint.add_waiter(slot);
                }
                return Ok(None);
            };
            if message.bytes().len() > length || message.handles().len() > count {
                return Err(AxiomError::InvalidArgument);
            }
            // All or nothing: the message's references move into the table.
            let mut received = [Handle::from_raw(0); MAX_HANDLES];
            for (index, transfer) in message.handles().iter().enumerate() {
                match handles.insert(transfer.kind, transfer.rights, transfer.id) {
                    Ok(handle) => {
                        if let Some(slot) = received.get_mut(index) {
                            *slot = handle;
                        }
                    }
                    Err(error) => {
                        for &handle in received.iter().take(index) {
                            let _ = handles.close(handle);
                        }
                        return Err(error);
                    }
                }
            }
            if let Ok(Object::Channel(endpoint)) = arena.get_mut(id) {
                endpoint.queue_mut().pop();
            }
            Ok(Some((message, received)))
        })?;
        match taken {
            Some((message, received)) => {
                return deliver(&message, &received, pointer, handles_pointer);
            }
            None => scheduler::block_current(Block::Message),
        }
    }
}

/// Copies a received message to the user buffers checked by `receive`.
fn deliver(
    message: &Message,
    received: &[Handle; MAX_HANDLES],
    pointer: u64,
    handles_pointer: u64,
) -> Result<u64, AxiomError> {
    let bytes = message.bytes();
    let count = message.handles().len();
    let mut encoded = [0u8; MAX_HANDLES * 4];
    let (slots, _) = encoded.as_chunks_mut::<4>();
    for (handle, slot) in received.iter().take(count).zip(slots.iter_mut()) {
        *slot = handle.to_raw().to_le_bytes();
    }
    let encoded = encoded
        .get(..count * 4)
        .ok_or(AxiomError::InvalidArgument)?;
    // SAFETY: `receive` checked that `[pointer, pointer + length)` and
    // `[handles_pointer, + 4 * handle_count)` are mapped user-writable in
    // this thread's address space (U6, U7), and the message fits both.
    unsafe {
        ring3::copy_to_user(pointer, bytes);
        ring3::copy_to_user(handles_pointer, encoded);
    }
    Ok(bytes.len() as u64 | ((count as u64) << 32))
}
