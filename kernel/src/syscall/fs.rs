//! File syscalls. Each validates in the same order as `write` (U6): the
//! handle through the caller's own table (slot, generation, kind, rights),
//! then lengths and flags, then user memory. Only then does it touch the
//! file system.
//!
//! Paths and data pass through bounded kernel buffers on the thread's kernel
//! stack. A syscall is never preempted (S1), so each one is atomic with
//! respect to other threads.

use abi::fs::{self as abi_fs, DirEntry, MAX_NAME, MAX_PATH, Stat};
use abi::{AxiomError, Handle, ObjectKind, Rights};
use handle_table::Access;
use object_arena::ObjectId;
use vfs::{FileSystem, Location, NodeId, OpenFile, OpenOptions, Position, Rename, Seek, Whence};

use super::user_memory::{MAX_COPY, Read, UserSlice, Write};
use super::{user_handle, with_own_handles};
use crate::filesystem::{self, Namespace, close, with_fs};
use crate::objects::{Object, arena_error, drop_reference};

/// A `File` handle in the caller's own table.
struct OwnFile {
    process: ObjectId,
    handle: Handle,
}

impl OwnFile {
    /// Runs `f` on the open-file description behind the handle, which must
    /// hold `rights`, and on the file system.
    fn with<R>(
        &self,
        rights: Rights,
        f: impl FnOnce(&mut OpenFile, &mut Namespace) -> Result<R, AxiomError>,
    ) -> Result<R, AxiomError> {
        with_own_handles(self.process, |arena, handles| {
            let id = handles.get(self.handle, Access::new(ObjectKind::File, rights))?;
            let file = arena.get_mut(id).map_err(arena_error)?.as_file_mut()?;
            with_fs(|fs| f(file, fs))
        })
    }
}

/// The node behind a `Directory` handle holding `rights`.
fn directory(process: ObjectId, handle: Handle, rights: Rights) -> Result<NodeId, AxiomError> {
    with_own_handles(process, |arena, handles| {
        let id = handles.get(handle, Access::new(ObjectKind::Directory, rights))?;
        arena.get(id).map_err(arena_error)?.as_directory()
    })
}

/// The node behind a `File` or `Directory` handle holding `rights`.
fn any_node(process: ObjectId, handle: Handle, rights: Rights) -> Result<NodeId, AxiomError> {
    with_own_handles(process, |arena, handles| {
        let (kind, _, _) = handles.resolve(handle)?;
        if kind != ObjectKind::File && kind != ObjectKind::Directory {
            return Err(AxiomError::WrongKind);
        }

        let id = handles.get(handle, Access::new(kind, rights))?;
        arena.get(id).map_err(arena_error)?.as_node()
    })
}

/// Copies a user path into `buffer` after validating its length and range.
/// An empty path (the base directory itself) reads no memory, so its
/// pointer is ignored, as for any zero-length buffer.
fn copy_path(pointer: u64, length: u64, buffer: &mut [u8; MAX_PATH]) -> Result<&[u8], AxiomError> {
    if length > MAX_PATH as u64 {
        return Err(AxiomError::InvalidPath);
    }
    let source = UserSlice::<Read>::new_unless_empty(pointer, length)?;

    source.read_to(buffer)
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
) -> Result<u64, AxiomError> {
    let file = OwnFile { process, handle };
    file.with(Rights::WRITE, |_, _| Ok(()))?;
    let source = UserSlice::<Read>::new(pointer, length)?;

    let mut buffer = [0u8; MAX_COPY];
    let data = source.read_to(&mut buffer)?;

    file.with(Rights::WRITE, |file, fs| file.write(fs, data))
        .map(|count| count as u64)
}

/// `read` on a `File` handle: never blocks; 0 at end of file.
#[expect(
    clippy::too_many_arguments,
    reason = "the syscall's register arguments and the caller"
)]
pub(super) fn read(
    process: ObjectId,
    handle: Handle,
    pointer: u64,
    length: u64,
) -> Result<u64, AxiomError> {
    let file = OwnFile { process, handle };
    file.with(Rights::READ, |_, _| Ok(()))?;
    let destination = UserSlice::<Write>::new(pointer, length)?;

    let mut buffer = [0u8; MAX_COPY];
    let space = buffer
        .get_mut(..destination.len())
        .ok_or(AxiomError::InvalidArgument)?;
    let count = file.with(Rights::READ, |file, fs| file.read(fs, space))?;

    let bytes = buffer.get(..count).ok_or(AxiomError::InvalidArgument)?;
    destination.write_from(bytes)?;
    Ok(count as u64)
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
) -> Result<u64, AxiomError> {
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
    directory(process, base_handle, needed | rights)?;
    let mut buffer = [0u8; MAX_PATH];
    let path = copy_path(pointer, length, &mut buffer)?;

    with_own_handles(process, |arena, handles| {
        let base_id = handles.get(base_handle, Access::new(ObjectKind::Directory, needed))?;
        let base_node = arena.get(base_id).map_err(arena_error)?.as_directory()?;

        // Creating or truncating changes the volume and cannot be undone, so
        // the arena slot and the handle slot must exist before it happens
        // (V4). The objects lock is held and a syscall is never preempted
        // (S1), so the slots found free here are still free below.
        let changes_volume = options.create || options.truncate;
        if changes_volume && !(arena.has_free_slot() && handles.has_free_slot()) {
            return Err(AxiomError::OutOfMemory);
        }

        let (node, kind) = with_fs(|fs| vfs::open(fs, Location::new(base_node, path), options))?;

        // The node is pinned; every failure below must unpin it.
        let (object, kind) = match kind {
            vfs::NodeKind::File => {
                let mut file = OpenFile::new(node, options);
                // The last close syncs a volume this description changed.
                if changes_volume {
                    file.mark_written();
                }
                (Object::File(file), ObjectKind::File)
            }
            vfs::NodeKind::Directory => (Object::Directory(node), ObjectKind::Directory),
        };
        let id = match arena.insert(object) {
            Ok(id) => id,
            Err(error) => {
                close(node);
                return Err(arena_error(error));
            }
        };

        match handles.insert(Access::new(kind, rights), id) {
            Ok(handle) => Ok(u64::from(handle.to_raw())),
            Err(error) => {
                // Only this function knows the id, so this is its last
                // reference; dropping the object leaves the pin to undo.
                drop_reference(arena, id);
                close(node);
                Err(error)
            }
        }
    })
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
) -> Result<u64, AxiomError> {
    let handle = user_handle(handle)?;
    OwnFile { process, handle }.with(Rights::NONE, |file, fs| {
        let seek = Seek {
            whence: Whence::try_from(whence)?,
            delta: offset.cast_signed(),
        };
        file.seek(fs, seek)
    })
}

/// `truncate(file, length)`.
pub(super) fn truncate(process: ObjectId, handle: u64, length: u64) -> Result<u64, AxiomError> {
    let handle = user_handle(handle)?;
    OwnFile { process, handle }
        .with(Rights::WRITE, |file, fs| {
            file.mark_written();
            fs.truncate(file.node(), length)
        })
        .map(|()| 0)
}

/// `sync(handle)`: any file or directory handle with `WRITE`.
pub(super) fn sync(process: ObjectId, handle: u64) -> Result<u64, AxiomError> {
    any_node(process, user_handle(handle)?, Rights::WRITE)?;
    filesystem::sync().map(|()| 0)
}

/// A namespace change is synced before its syscall returns; a failed one
/// changed nothing, or left the volume degraded.
fn synced(result: Result<(), AxiomError>) -> Result<u64, AxiomError> {
    result.and_then(|()| filesystem::sync()).map(|()| 0)
}

/// `stat(handle, pointer)`.
pub(super) fn stat(process: ObjectId, handle: u64, pointer: u64) -> Result<u64, AxiomError> {
    let node = any_node(process, user_handle(handle)?, Rights::READ)?;
    let destination = UserSlice::<Write>::new(pointer, Stat::SIZE as u64)?;

    let record = with_fs(|fs| fs.stat(node))?.encode();
    destination.write_from(&record)?;
    Ok(0)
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
) -> Result<u64, AxiomError> {
    let node = directory(process, user_handle(handle)?, Rights::READ)?;
    let destination = UserSlice::<Write>::new(pointer, length)?;

    let mut name = [0u8; MAX_NAME];
    let Some((kind, name_len)) = with_fs(|fs| fs.readdir(Position::new(node, index), &mut name))?
    else {
        return Ok(0);
    };
    let mut record = [0u8; DirEntry::HEADER_SIZE + MAX_NAME];
    let name = name.get(..name_len).ok_or(AxiomError::InvalidArgument)?;
    let total = DirEntry::encode(kind, name, &mut record).ok_or(AxiomError::InvalidArgument)?;

    // An entry longer than the caller's buffer is refused whole.
    let bytes = record.get(..total).ok_or(AxiomError::InvalidArgument)?;
    destination.write_from(bytes)?;
    Ok(total as u64)
}

/// The base directory for a path operation that modifies the tree.
fn writable_base(process: ObjectId, handle: u64) -> Result<NodeId, AxiomError> {
    directory(process, user_handle(handle)?, Rights::READ | Rights::WRITE)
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
) -> Result<u64, AxiomError> {
    let base = writable_base(process, handle)?;
    let mut buffer = [0u8; MAX_PATH];
    let path = copy_path(pointer, length, &mut buffer)?;
    synced(with_fs(|fs| vfs::mkdir(fs, base, path)))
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
) -> Result<u64, AxiomError> {
    let base = writable_base(process, handle)?;
    let mut buffer = [0u8; MAX_PATH];
    let path = copy_path(pointer, length, &mut buffer)?;
    synced(with_fs(|fs| vfs::unlink(fs, base, path)))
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
) -> Result<u64, AxiomError> {
    let base = writable_base(process, handle)?;
    let mut buffer = [0u8; MAX_PATH];
    let path = copy_path(pointer, length, &mut buffer)?;
    synced(with_fs(|fs| vfs::rmdir(fs, base, path)))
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
) -> Result<u64, AxiomError> {
    let base = writable_base(process, handle)?;
    let mut from_buffer = [0u8; MAX_PATH];
    let from = copy_path(from, from_length, &mut from_buffer)?;

    let mut to_buffer = [0u8; MAX_PATH];
    let to = copy_path(to, to_length, &mut to_buffer)?;
    synced(with_fs(|fs| vfs::rename(fs, Rename { base, from, to })))
}
