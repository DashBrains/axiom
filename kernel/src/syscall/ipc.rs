//! Channel syscalls (M17, M18; ADR 0020, ADR 0021): `channel`, `send`,
//! `receive`, and `wait_any`.
//!
//! Each validates in the usual order (U6): handles through the caller's own
//! table (slot, generation, kind, rights), then counts and lengths, then
//! user memory, and only then changes anything. A refused `send` queues
//! nothing and takes no reference; a refused `receive` leaves the message
//! queued and the caller's table as it was.

use abi::channel::{ENDPOINT_RIGHTS, FOREVER, MAX_BYTES, MAX_HANDLES, MAX_WAIT};
use abi::process::Grant;
use abi::{AxiomError, Handle, ObjectKind, Rights};
use handle_table::Access;
use object_arena::ObjectId;

use super::{check_user_range, user_handle, with_own_handles};
use crate::arch::ring3;
use crate::devices;
use crate::ipc::{self, Message, Transfer};
use crate::objects::{Object, arena_error};
use crate::scheduler::{self, Block, clock};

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
        let a = match handles.insert(Access::new(ObjectKind::Channel, ENDPOINT_RIGHTS), first) {
            Ok(handle) => handle,
            Err(error) => {
                undo(arena);
                return Err(error);
            }
        };
        match handles.insert(Access::new(ObjectKind::Channel, ENDPOINT_RIGHTS), second) {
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
        handles.get(endpoint, Access::new(ObjectKind::Channel, Rights::WRITE))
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
        let id = handles.get(endpoint, Access::new(ObjectKind::Channel, Rights::WRITE))?;
        let peer = match arena.get(id).map_err(arena_error)? {
            Object::Channel(endpoint) => endpoint.peer(),
            _ => return Err(AxiomError::WrongKind),
        };
        // Every handle is checked before any reference is taken.
        let mut transfers = [Transfer::default(); MAX_HANDLES];
        for (grant, transfer) in grants.iter().flatten().zip(transfers.iter_mut()) {
            let (kind, held, object) = handles.resolve(grant.handle)?;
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
        let carried = transfers
            .iter()
            .filter(|transfer| transfer.kind == ObjectKind::Channel)
            .count();
        match arena.get(peer) {
            Ok(Object::Channel(peer)) if peer.queue().is_full() => return Err(AxiomError::Busy),
            // An endpoint in a queue takes no endpoints (ADR 0021).
            Ok(Object::Channel(peer)) if carried > 0 && peer.queued_in() > 0 => {
                return Err(AxiomError::Busy);
            }
            Ok(Object::Channel(_)) => {}
            _ => return Err(AxiomError::PeerClosed),
        }
        for transfer in transfers.iter().filter(|t| t.kind == ObjectKind::Channel) {
            if transfer.id == peer {
                // An endpoint cannot sit in its own queue.
                return Err(AxiomError::InvalidArgument);
            }
            match arena.get(transfer.id).map_err(arena_error)? {
                // Only an endpoint that holds no endpoints can travel.
                Object::Channel(sent) if sent.holds() > 0 => return Err(AxiomError::Busy),
                Object::Channel(_) => {}
                _ => return Err(AxiomError::WrongKind),
            }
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
                peer.adjust_holds(true, carried as u16);
                peer.wake();
            }
            _ => return Err(AxiomError::PeerClosed),
        }
        for transfer in transfers.iter().filter(|t| t.kind == ObjectKind::Channel) {
            if let Ok(Object::Channel(sent)) = arena.get_mut(transfer.id) {
                sent.adjust_queued_in(true);
            }
        }
        Ok(0)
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
        handles.get(endpoint, Access::new(ObjectKind::Channel, Rights::READ))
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
            let id = handles.get(endpoint, Access::new(ObjectKind::Channel, Rights::READ))?;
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
                match handles.insert(Access::new(transfer.kind, transfer.rights), transfer.id) {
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
            let carried = message
                .handles()
                .iter()
                .filter(|transfer| transfer.kind == ObjectKind::Channel)
                .count();
            if let Ok(Object::Channel(endpoint)) = arena.get_mut(id) {
                endpoint.queue_mut().pop();
                endpoint.adjust_holds(false, carried as u16);
            }
            for transfer in message.handles() {
                if transfer.kind == ObjectKind::Channel
                    && let Ok(Object::Channel(moved)) = arena.get_mut(transfer.id)
                {
                    moved.adjust_queued_in(false);
                }
            }
            Ok(Some((message, received)))
        })?;
        match taken {
            Some((message, received)) => {
                return deliver(&message, &received, pointer, handles_pointer);
            }
            None => scheduler::block_current(Block::Message { deadline: u64::MAX }),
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

/// `wait_any(handles, count, timeout)`: the index of the first endpoint
/// with a message or without a peer.
pub(crate) fn wait_any(
    caller: ObjectId,
    pointer: u64,
    count: u64,
    timeout: u64,
) -> Result<u64, AxiomError> {
    let count = usize::try_from(count)
        .ok()
        .filter(|count| (1..=MAX_WAIT).contains(count))
        .ok_or(AxiomError::InvalidArgument)?;
    check_user_range(pointer, (count * 4) as u64, false)?;
    let mut raw = [0u8; MAX_WAIT * 4];
    let raw = raw
        .get_mut(..count * 4)
        .ok_or(AxiomError::InvalidArgument)?;
    // SAFETY: the range was checked above to lie in the user window and be
    // mapped user-readable in the caller's address space (U6, U7).
    unsafe { ring3::copy_from_user(pointer, raw) };
    let mut set = [Handle::from_raw(0); MAX_WAIT];
    let (words, _) = raw.as_chunks::<4>();
    for (word, handle) in words.iter().zip(set.iter_mut()) {
        *handle = Handle::from_raw(u32::from_le_bytes(*word));
    }
    let set = set.get(..count).ok_or(AxiomError::InvalidArgument)?;
    let deadline = match timeout {
        FOREVER => FOREVER,
        ticks => clock::ticks().saturating_add(ticks),
    };
    let slot = scheduler::current_slot();
    loop {
        // Every handle is checked on every pass, before anything waits.
        let mut polls_device = false;
        let ready = with_own_handles(caller, |arena, handles| {
            let mut ids = [ObjectId::from_raw(0); MAX_WAIT];
            for (&handle, id) in set.iter().zip(ids.iter_mut()) {
                let (kind, _, _) = handles.resolve(handle)?;
                if kind != ObjectKind::Channel && kind != ObjectKind::NetDevice {
                    return Err(AxiomError::WrongKind);
                }
                *id = handles.get(handle, Access::new(kind, Rights::READ))?;
            }
            let ids = ids.get(..count).ok_or(AxiomError::InvalidArgument)?;
            let mut ready = None;
            for (index, &id) in ids.iter().enumerate() {
                let now = match arena.get(id).map_err(arena_error)? {
                    Object::Channel(endpoint) => {
                        endpoint.has_message() || !ipc::is_live(arena, endpoint.peer())
                    }
                    // A polled device (M19): `NET` comes after `OBJECTS`.
                    Object::NetDevice => {
                        polls_device = true;
                        devices::net::ready()
                    }
                    _ => return Err(AxiomError::WrongKind),
                };
                if now {
                    ready = Some(index);
                    break;
                }
            }
            if ready.is_none() {
                scheduler::prepare_message_wait();
            }
            for &id in ids {
                if let Ok(Object::Channel(endpoint)) = arena.get_mut(id) {
                    match ready {
                        Some(_) => endpoint.remove_waiter(slot),
                        None => endpoint.add_waiter(slot),
                    }
                }
            }
            Ok(ready)
        })?;
        if let Some(index) = ready {
            return Ok(index as u64);
        }
        if deadline != FOREVER && clock::ticks() >= deadline {
            with_own_handles(caller, |arena, handles| {
                for &handle in set {
                    if let Ok((_, _, id)) = handles.resolve(handle)
                        && let Ok(Object::Channel(endpoint)) = arena.get_mut(id)
                    {
                        endpoint.remove_waiter(slot);
                    }
                }
                Ok(())
            })?;
            return Err(AxiomError::TimedOut);
        }
        // The device has no interrupt to wake a waiter: poll it again
        // after `POLL_TICKS` (ADR 0022).
        let wake = match polls_device {
            true => deadline.min(clock::ticks().saturating_add(devices::net::POLL_TICKS)),
            false => deadline,
        };
        scheduler::block_current(Block::Message { deadline: wake });
    }
}
