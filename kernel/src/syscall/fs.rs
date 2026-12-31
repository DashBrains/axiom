//! File syscalls. Each validates in the same order as `write` (U6): the
//! handle through the caller's own table (slot, generation, kind, rights),
//! then lengths and flags, then user memory. Only then does it touch the
//! file system.
//!
//! The file system can wait for the disk, so a call works on it with no
//! `OBJECTS` lock held and on kernel memory only (ADR 0045). It has three
//! parts.
//!
//! 1. Rounds check the call and copy its input ([`complete`]). The call keeps
//!    a copy of the open-file description, and a reference to its object, so
//!    a close cannot take the node away.
//! 2. The file system runs. Nothing gives up the CPU meanwhile, so calls on
//!    one description take turns.
//! 3. The call gives its reference back, because this part can wait and an
//!    ended thread gives back nothing (U9). One round checks the handle and
//!    the output buffer again, and commits the output, the offset, or the new
//!    handle. If the output page is absent now, the call waits and starts
//!    again. A call that changed the volume looks up no handle again and
//!    reports what it did.
//!
//! Paths and data pass through bounded kernel buffers on the thread's kernel
//! stack.

use abi::fs::{self as abi_fs, DirEntry, MAX_NAME, MAX_PATH, Stat};
use abi::{AxiomError, Handle, ObjectKind, Rights};
use handle_table::Access;
use object_arena::ObjectId;
use vfs::{FileSystem, Location, NodeId, OpenFile, OpenOptions, Position, Rename, Seek, Whence};

use super::user_memory::{MAX_COPY, Read, Round, Stop, UserBuffer, Write, attempt, complete};
use super::{check_rights, user_handle, with_own_handles};
use crate::filesystem::{self, close, with_fs};
use crate::objects::wait::CallError;
use crate::objects::{self, Object, ObjectArena, ProcessHandles, arena_error, drop_reference};
use crate::process as task;

/// An open file or directory that a call uses while it holds no lock: the
/// object, which it keeps alive with its own reference, and a copy of `T`,
/// what the object held when the call checked it.
pub(super) struct Held<T> {
    object: ObjectId,
    value: T,
}

/// What a call takes from a checked object: the object with a new reference,
/// and the copy. It leaves the round and goes straight into [`Held::new`].
pub(super) type Taken<T> = (ObjectId, T);

impl<T> Held<T> {
    /// Owns the reference that [`Held::take`] or [`take_node`] took.
    pub(super) fn new((object, value): Taken<T>) -> Self {
        Self { object, value }
    }
}

impl<T> Drop for Held<T> {
    /// Gives the reference back. It can be the last, which closes the file,
    /// so no lock may be held here (O3).
    fn drop(&mut self) {
        objects::release(&[self.object]);
    }
}

impl Held<OpenFile> {
    /// Takes the open-file description `id` for work without the lock.
    pub(super) fn take(arena: &mut ObjectArena, id: ObjectId) -> Result<Taken<OpenFile>, Stop> {
        let file = *arena.get(id).map_err(arena_error)?.as_file()?;
        arena.retain(id).map_err(arena_error)?;
        Ok((id, file))
    }

    pub(super) const fn node(&self) -> NodeId {
        self.value.node()
    }

    /// Stores the description back after a change that is already done. It
    /// uses no handle, so it also works when the handle was closed meanwhile.
    fn store(&self) -> Result<(), AxiomError> {
        objects::with_objects(|arena, _| {
            let file = arena.get_mut(self.object).map_err(arena_error)?;
            *file.as_file_mut()? = self.value;
            Ok(())
        })
    }
}

/// Takes the node `id` pins, a file or directory, for work without the lock.
fn take_node(arena: &mut ObjectArena, id: ObjectId) -> Result<Taken<NodeId>, Stop> {
    let node = arena.get(id).map_err(arena_error)?.as_node()?;
    arena.retain(id).map_err(arena_error)?;
    Ok((id, node))
}

/// The object behind a `File` or `Directory` handle holding `rights`.
fn file_or_directory(
    handles: &ProcessHandles,
    handle: Handle,
    rights: Rights,
) -> Result<ObjectId, AxiomError> {
    let (kind, _, _) = handles.resolve(handle)?;
    if kind != ObjectKind::File && kind != ObjectKind::Directory {
        return Err(AxiomError::WrongKind);
    }

    handles.get(handle, Access::new(kind, rights))
}

const fn file(rights: Rights) -> Access {
    Access::new(ObjectKind::File, rights)
}

const fn directory(rights: Rights) -> Access {
    Access::new(ObjectKind::Directory, rights)
}

/// Checks the caller's `handle` before the numbers among the arguments. Every
/// round checks it again.
fn check_handle(process: ObjectId, handle: Handle, access: Access) -> Result<(), AxiomError> {
    with_own_handles(process, |_, handles| handles.get(handle, access)).map(|_| ())
}

/// A user path. An empty path (the base directory itself) reads no memory, so
/// its pointer is ignored, as for any zero-length buffer.
fn path_buffer(pointer: u64, length: u64) -> Result<UserBuffer<Read>, AxiomError> {
    if length > MAX_PATH as u64 {
        return Err(AxiomError::InvalidPath);
    }

    UserBuffer::new_unless_empty(pointer, length)
}

/// `write` on a `File` handle: validated like the console path, then
/// all-or-nothing at the description's offset.
#[expect(
    clippy::too_many_arguments,
    reason = "the syscall's register arguments and the caller"
)]
pub(super) fn write(
    process: ObjectId,
    handle: Handle,
    pointer: u64,
    length: u64,
) -> Result<u64, CallError> {
    check_handle(process, handle, file(Rights::WRITE))?;
    let source = UserBuffer::<Read>::new(pointer, length)?;

    let mut buffer = [0u8; MAX_COPY];
    let mut description = Held::new(complete(process, |round| {
        let id = round.handles.get(handle, file(Rights::WRITE))?;
        let source = round.memory.check(round.arena, &source)?;
        let present = round.memory.ready()?;

        source.read_to(&present, &mut buffer)?;
        Held::take(round.arena, id)
    })?);

    let data = buffer
        .get(..source.len())
        .ok_or(AxiomError::InvalidArgument)?;
    let count = with_fs(|fs| description.value.write(fs, data))?;

    description.store()?;
    Ok(count as u64)
}

/// `read` on a `File` handle: 0 at end of file. It waits for no data, only
/// for an absent page of its buffer.
#[expect(
    clippy::too_many_arguments,
    reason = "the syscall's register arguments and the caller"
)]
pub(super) fn read(
    process: ObjectId,
    handle: Handle,
    pointer: u64,
    length: u64,
) -> Result<u64, CallError> {
    check_handle(process, handle, file(Rights::READ))?;
    let destination = UserBuffer::<Write>::new(pointer, length)?;

    let mut buffer = [0u8; MAX_COPY];
    let space = buffer
        .get_mut(..destination.len())
        .ok_or(AxiomError::InvalidArgument)?;
    loop {
        let mut description = Held::new(complete(process, |round| {
            let id = round.handles.get(handle, file(Rights::READ))?;
            round.memory.check(round.arena, &destination)?;
            round.memory.ready()?;
            Held::take(round.arena, id)
        })?);

        let count = with_fs(|fs| description.value.read(fs, space))?;
        let updated = description.value;
        drop(description);

        let bytes = space.get(..count).ok_or(AxiomError::InvalidArgument)?;
        let done = attempt(process, |round| {
            let id = round.handles.get(handle, file(Rights::READ))?;
            let destination = round.memory.check(round.arena, &destination)?;
            let present = round.memory.ready()?;

            let file = round.arena.get_mut(id).map_err(arena_error)?;
            *file.as_file_mut()? = updated;
            destination.write_from(&present, bytes)?;
            Ok(count as u64)
        })?;
        if let Some(count) = done {
            return Ok(count);
        }
    }
}

/// Splits `open`'s flags into the rights of the new handle and the options
/// for the path walk.
fn parse_open_flags(flags: u64) -> Result<(Rights, OpenOptions), AxiomError> {
    let rights = u16::try_from(flags & 0xffff)
        .ok()
        .and_then(Rights::from_bits)
        .filter(|rights| abi_fs::OPEN_RIGHTS.contains(*rights))
        .ok_or(AxiomError::InvalidArgument)?;
    if flags & !0xffff & !abi_fs::OPTIONS != 0 {
        return Err(AxiomError::InvalidArgument);
    }

    let options = OpenOptions {
        create: flags & abi_fs::CREATE != 0,
        exclusive: flags & abi_fs::EXCLUSIVE != 0,
        truncate: flags & abi_fs::TRUNCATE != 0,
        append: flags & abi_fs::APPEND != 0,
        directory: flags & abi_fs::DIRECTORY != 0,
    };
    if (options.truncate || options.append) && !rights.contains(Rights::WRITE) {
        return Err(AxiomError::InvalidArgument);
    }

    Ok((rights, options))
}

/// `open(directory, path, path_length, flags)`.
#[expect(
    clippy::too_many_arguments,
    reason = "the syscall's register arguments and the caller"
)]
pub(super) fn open(
    process: ObjectId,
    base: u64,
    pointer: u64,
    length: u64,
    flags: u64,
) -> Result<u64, CallError> {
    let base_handle = user_handle(base)?;
    let (rights, options) = parse_open_flags(flags)?;

    // Traversal needs READ on the base; creating an entry also needs WRITE.
    // A handle opened beneath the base gets no more rights than it holds
    // (H4).
    let needed = if options.create {
        Rights::READ | Rights::WRITE
    } else {
        Rights::READ
    };
    let version = with_own_handles(process, |arena, handles| {
        check_rights(arena, process, rights)?;
        handles.get(base_handle, directory(needed | rights))?;
        task::version(arena, process)
    })?;
    let source = path_buffer(pointer, length)?;

    // Creating or truncating changes the volume and cannot be undone, so the
    // arena slot and the handle slot must exist before it happens (V4).
    // Nothing gives up the CPU until the handle is stored, so the slots found
    // free here are still free then. A thread that is marked meanwhile stores none.
    let changes_volume = options.create || options.truncate;
    let mut buffer = [0u8; MAX_PATH];
    let (base, new_rights) = complete(process, |round| {
        let id = round.handles.get(base_handle, directory(needed | rights))?;
        let (_, held, _) = round.handles.resolve(base_handle)?;
        let new_rights = task::copied_rights(version, held, rights);
        let source = round.memory.check(round.arena, &source)?;
        if changes_volume && !(round.arena.has_free_slot() && round.handles.has_free_slot()) {
            return Err(AxiomError::OutOfMemory.into());
        }
        let present = round.memory.ready()?;

        source.read_to(&present, &mut buffer)?;
        Ok((take_node(round.arena, id)?, new_rights))
    })?;
    let base = Held::new(base);
    let path = buffer
        .get(..source.len())
        .ok_or(AxiomError::InvalidArgument)?;

    let (node, kind) = with_fs(|fs| vfs::open(fs, Location::new(base.value, path), options))?;

    // The node is pinned; every failure below must unpin it.
    let file = match kind {
        vfs::NodeKind::File => {
            let mut file = OpenFile::new(node, options);
            // The last close syncs a volume this description changed.
            if changes_volume {
                file.mark_written();
            }
            Some(file)
        }
        vfs::NodeKind::Directory => None,
    };
    let object = file.map_or(Object::Directory(node), Object::File);
    let kind = object.kind();
    let opened = with_own_handles(process, |arena, handles| {
        if !changes_volume {
            handles.get(base_handle, directory(needed | rights))?;
        }

        let id = arena.insert(object).map_err(arena_error)?;
        handles
            .insert(Access::new(kind, new_rights), id)
            // Only this function knows the id, so this is its last reference;
            // dropping the object leaves the pin to undo.
            .inspect_err(|_| drop_reference(arena, id))
    });
    match opened {
        Ok(handle) => Ok(u64::from(handle.to_raw())),
        Err(error) => {
            // The volume can be changed by now, so this is a close as any other.
            match file {
                Some(file) => objects::close_file(&file),
                None => close(node),
            }
            Err(error.into())
        }
    }
}

/// `seek(file, offset, whence)`: needs no right; the offset belongs to the
/// description.
#[expect(
    clippy::too_many_arguments,
    reason = "the syscall's register arguments and the caller"
)]
pub(super) fn seek(
    process: ObjectId,
    handle: u64,
    offset: u64,
    whence: u64,
) -> Result<u64, CallError> {
    let handle = user_handle(handle)?;
    let mut description = Held::new(take_file(process, handle, Rights::NONE)?);
    let seek = Seek {
        whence: Whence::try_from(whence)?,
        delta: offset.cast_signed(),
    };

    let offset = with_fs(|fs| description.value.seek(fs, seek))?;

    with_own_handles(process, |arena, handles| {
        let id = handles.get(handle, file(Rights::NONE))?;
        *arena.get_mut(id).map_err(arena_error)?.as_file_mut()? = description.value;
        Ok(())
    })?;
    Ok(offset)
}

/// `truncate(file, length)`.
pub(super) fn truncate(process: ObjectId, handle: u64, length: u64) -> Result<u64, CallError> {
    let handle = user_handle(handle)?;
    let mut description = Held::new(take_file(process, handle, Rights::WRITE)?);

    // The last close syncs the volume, also after a truncate that failed.
    description.value.mark_written();
    description.store()?;
    with_fs(|fs| fs.truncate(description.node(), length))?;
    Ok(0)
}

/// Takes the description behind the caller's `handle`, for a call without a
/// buffer.
fn take_file(
    process: ObjectId,
    handle: Handle,
    rights: Rights,
) -> Result<Taken<OpenFile>, CallError> {
    complete(process, |round| {
        let id = round.handles.get(handle, file(rights))?;
        Held::take(round.arena, id)
    })
}

/// `sync(handle)`: any file or directory handle with `WRITE`.
pub(super) fn sync(process: ObjectId, handle: u64) -> Result<u64, AxiomError> {
    let handle = user_handle(handle)?;
    with_own_handles(process, |_, handles| {
        file_or_directory(handles, handle, Rights::WRITE)
    })?;
    filesystem::sync().map(|()| 0)
}

/// A namespace change is synced before its syscall returns; a failed one
/// changed nothing, or left the volume degraded.
fn synced(result: Result<(), AxiomError>) -> Result<u64, AxiomError> {
    result.and_then(|()| filesystem::sync()).map(|()| 0)
}

/// `stat(handle, pointer)`.
pub(super) fn stat(process: ObjectId, handle: u64, pointer: u64) -> Result<u64, CallError> {
    let handle = user_handle(handle)?;
    let destination = UserBuffer::<Write>::new(pointer, Stat::SIZE as u64)?;
    let find = |handles: &ProcessHandles| file_or_directory(handles, handle, Rights::READ);

    loop {
        let node = Held::new(complete(process, |round| {
            let id = find(round.handles)?;
            round.memory.check(round.arena, &destination)?;
            round.memory.ready()?;
            take_node(round.arena, id)
        })?);

        let record = with_fs(|fs| fs.stat(node.value))?.encode();
        drop(node);

        let done = attempt(process, |round| {
            find(round.handles)?;
            deliver(round, &destination, &record)
        })?;
        if done.is_some() {
            return Ok(0);
        }
    }
}

/// The last round of a call whose only effect is its output. Output that does
/// not fit is refused whole, before any wait.
fn deliver(round: &Round<'_>, destination: &UserBuffer<Write>, bytes: &[u8]) -> Result<(), Stop> {
    let destination = round.memory.check(round.arena, destination)?;
    if bytes.len() > destination.len() {
        return Err(AxiomError::InvalidArgument.into());
    }
    let present = round.memory.ready()?;

    destination.write_from(&present, bytes)?;
    Ok(())
}

/// `readdir(directory, index, pointer, length)`.
#[expect(
    clippy::too_many_arguments,
    reason = "the syscall's register arguments and the caller"
)]
pub(super) fn readdir(
    process: ObjectId,
    handle: u64,
    index: u64,
    pointer: u64,
    length: u64,
) -> Result<u64, CallError> {
    let handle = user_handle(handle)?;
    check_handle(process, handle, directory(Rights::READ))?;
    let destination = UserBuffer::<Write>::new(pointer, length)?;

    loop {
        let node = Held::new(complete(process, |round| {
            let id = round.handles.get(handle, directory(Rights::READ))?;
            round.memory.check(round.arena, &destination)?;
            round.memory.ready()?;
            take_node(round.arena, id)
        })?);

        let mut name = [0u8; MAX_NAME];
        let entry = with_fs(|fs| fs.readdir(Position::new(node.value, index), &mut name))?;
        drop(node);

        // After the last entry the result is 0 bytes.
        let mut record = [0u8; DirEntry::HEADER_SIZE + MAX_NAME];
        let total = match entry {
            Some((kind, name_len)) => {
                let name = name.get(..name_len).ok_or(AxiomError::InvalidArgument)?;
                DirEntry::encode(kind, name, &mut record).ok_or(AxiomError::InvalidArgument)?
            }
            None => 0,
        };
        let bytes = record.get(..total).ok_or(AxiomError::InvalidArgument)?;

        let done = attempt(process, |round| {
            round.handles.get(handle, directory(Rights::READ))?;
            deliver(round, &destination, bytes)
        })?;
        if done.is_some() {
            return Ok(total as u64);
        }
    }
}

/// The base directory of a path operation that modifies the tree, and the
/// path, copied into `buffer`.
#[expect(
    clippy::too_many_arguments,
    reason = "the syscall's register arguments, the caller, and the buffer"
)]
fn base_and_path(
    process: ObjectId,
    handle: u64,
    source: (u64, u64),
    buffer: &mut [u8; MAX_PATH],
) -> Result<(Held<NodeId>, &[u8]), CallError> {
    let handle = user_handle(handle)?;
    let access = directory(Rights::READ | Rights::WRITE);
    check_handle(process, handle, access)?;
    let (pointer, length) = source;
    let source = path_buffer(pointer, length)?;

    let base = Held::new(complete(process, |round| {
        let id = round.handles.get(handle, access)?;
        let source = round.memory.check(round.arena, &source)?;
        let present = round.memory.ready()?;

        source.read_to(&present, buffer)?;
        take_node(round.arena, id)
    })?);
    let path = buffer
        .get(..source.len())
        .ok_or(AxiomError::InvalidArgument)?;
    Ok((base, path))
}

/// `mkdir(directory, path, path_length)`.
#[expect(
    clippy::too_many_arguments,
    reason = "the syscall's register arguments and the caller"
)]
pub(super) fn mkdir(
    process: ObjectId,
    handle: u64,
    pointer: u64,
    length: u64,
) -> Result<u64, CallError> {
    let mut buffer = [0u8; MAX_PATH];
    let (base, path) = base_and_path(process, handle, (pointer, length), &mut buffer)?;
    Ok(synced(with_fs(|fs| vfs::mkdir(fs, base.value, path)))?)
}

/// `unlink(directory, path, path_length)`.
#[expect(
    clippy::too_many_arguments,
    reason = "the syscall's register arguments and the caller"
)]
pub(super) fn unlink(
    process: ObjectId,
    handle: u64,
    pointer: u64,
    length: u64,
) -> Result<u64, CallError> {
    let mut buffer = [0u8; MAX_PATH];
    let (base, path) = base_and_path(process, handle, (pointer, length), &mut buffer)?;
    Ok(synced(with_fs(|fs| vfs::unlink(fs, base.value, path)))?)
}

/// `rmdir(directory, path, path_length)`.
#[expect(
    clippy::too_many_arguments,
    reason = "the syscall's register arguments and the caller"
)]
pub(super) fn rmdir(
    process: ObjectId,
    handle: u64,
    pointer: u64,
    length: u64,
) -> Result<u64, CallError> {
    let mut buffer = [0u8; MAX_PATH];
    let (base, path) = base_and_path(process, handle, (pointer, length), &mut buffer)?;
    Ok(synced(with_fs(|fs| vfs::rmdir(fs, base.value, path)))?)
}

/// `rename(directory, from, from_length, to, to_length)`.
#[expect(
    clippy::too_many_arguments,
    reason = "the syscall's register arguments and the caller"
)]
pub(super) fn rename(
    process: ObjectId,
    handle: u64,
    from: u64,
    from_length: u64,
    to: u64,
    to_length: u64,
) -> Result<u64, CallError> {
    let handle = user_handle(handle)?;
    let access = directory(Rights::READ | Rights::WRITE);
    check_handle(process, handle, access)?;
    let from_source = path_buffer(from, from_length)?;
    let to_source = path_buffer(to, to_length)?;

    let mut from_buffer = [0u8; MAX_PATH];
    let mut to_buffer = [0u8; MAX_PATH];
    let base = Held::new(complete(process, |round| {
        let id = round.handles.get(handle, access)?;
        let from = round.memory.check(round.arena, &from_source)?;
        let to = round.memory.check(round.arena, &to_source)?;
        let present = round.memory.ready()?;

        from.read_to(&present, &mut from_buffer)?;
        to.read_to(&present, &mut to_buffer)?;
        take_node(round.arena, id)
    })?);

    let from = from_buffer
        .get(..from_source.len())
        .ok_or(AxiomError::InvalidArgument)?;
    let to = to_buffer
        .get(..to_source.len())
        .ok_or(AxiomError::InvalidArgument)?;
    let base = base.value;
    Ok(synced(with_fs(|fs| {
        vfs::rename(fs, Rename { base, from, to })
    }))?)
}
