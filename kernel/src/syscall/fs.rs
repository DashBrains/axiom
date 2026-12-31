//! File syscalls. Each validates in the same order as `write` (U6): the
//! handle through the caller's own table (slot, generation, kind, rights),
//! then lengths and flags, then user memory. Only then does it touch the
//! file system.
//!
//! The file system can wait for the disk, so a call works on it with no
//! `OBJECTS` lock held and on kernel memory only (ADR 0045). It has three
//! parts.
//!
//! 1. Rounds check the call and copy its input. A reference pins the node
//!    while the call waits and uses it.
//! 2. The file turn serializes accesses to one description. Its owner can
//!    wait for the namespace and disk turn. Path calls only need the latter.
//! 3. The call commits its output, position, or new handle. A read that has
//!    to wait for an output page returns both turns and starts again.
//!
//! Paths and data pass through bounded kernel buffers on the thread's kernel
//! stack.

use abi::fs::{self as abi_fs, DirEntry, MAX_NAME, MAX_PATH, Stat};
use abi::{AxiomError, Handle, ObjectKind, Rights};
use fat32::{Growth, GrowthStep};
use handle_table::Access;
use object_arena::{ObjectId, Reservation};
use vfs::{FileSystem, Location, NodeId, OpenFile, OpenOptions, Position, Rename, Seek, Whence};

use super::user_memory::{MAX_COPY, Read, Round, Stop, UserBuffer, Write, attempt, complete};
use super::{check_rights, user_handle, with_own_handles};
use crate::filesystem::turn::{Target, Turn};
use crate::filesystem::{self, Namespace, with_fs};
use crate::objects::wait::CallError;
use crate::objects::{
    self, File, Object, ObjectArena, ProcessHandles, arena_error, drop_reference,
};
use crate::process as task;
use crate::scheduler;

/// A retained reference to the file or directory whose node a call uses.
pub(super) struct Held {
    object: ObjectId,
    node: NodeId,
}

impl Held {
    pub(super) fn new((object, node): (ObjectId, NodeId)) -> Self {
        Self { object, node }
    }

    pub(super) fn take(arena: &mut ObjectArena, id: ObjectId) -> Result<(ObjectId, NodeId), Stop> {
        let node = arena.get(id).map_err(arena_error)?.as_node()?;
        arena.retain(id).map_err(arena_error)?;
        Ok((id, node))
    }

    pub(super) const fn node(&self) -> NodeId {
        self.node
    }

    pub(super) fn file_turn(&self) -> Result<Turn, AxiomError> {
        Turn::take(Target::File(self.object))
    }

    /// Reads the description while its turn is held, after any earlier writer.
    fn description(&self) -> Result<OpenFile, AxiomError> {
        objects::with_objects(|arena, _| {
            Ok(*arena.get(self.object).map_err(arena_error)?.as_file()?)
        })
    }

    /// Commits a position after the data has changed. The retained object
    /// remains live even when another thread closed the original handle.
    fn store(&self, description: OpenFile) -> Result<(), AxiomError> {
        objects::with_objects(|arena, _| {
            let file = arena.get_mut(self.object).map_err(arena_error)?;
            *file.as_file_mut()? = description;
            Ok(())
        })
    }
}

impl Drop for Held {
    /// Giving back the last reference may wait for the disk turn (O3).
    fn drop(&mut self) {
        objects::release(&[self.object]);
    }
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
    let file = Held::new(complete(process, |round| {
        let id = round.handles.get(handle, file(Rights::WRITE))?;
        let source = round.memory.check(round.arena, &source)?;
        let present = round.memory.ready()?;

        source.read_to(&present, &mut buffer)?;
        Held::take(round.arena, id)
    })?);

    let data = buffer
        .get(..source.len())
        .ok_or(AxiomError::InvalidArgument)?;
    let _turn = file.file_turn()?;
    let mut description = file.description()?;
    let count = with_fs(|fs| description.write(fs, data))?;
    #[cfg(feature = "test-smp-files")]
    crate::tests::smp_files::at(crate::tests::smp_files::Point::WriteData);

    file.store(description)?;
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
        let file_ref = Held::new(complete(process, |round| {
            let id = round.handles.get(handle, file(Rights::READ))?;
            round.memory.check(round.arena, &destination)?;
            round.memory.ready()?;
            Held::take(round.arena, id)
        })?);

        let turn = file_ref.file_turn()?;
        let mut updated = file_ref.description()?;
        let count = with_fs(|fs| updated.read(fs, space))?;
        #[cfg(feature = "test-smp-files")]
        crate::tests::smp_files::at(crate::tests::smp_files::Point::ReadData);

        let bytes = space.get(..count).ok_or(AxiomError::InvalidArgument)?;
        let release = (turn, file_ref);
        let done = attempt(
            process,
            |round| {
                let id = round.handles.get(handle, file(Rights::READ))?;
                let destination = round.memory.check(round.arena, &destination)?;
                let present = round.memory.ready()?;

                let file = round.arena.get_mut(id).map_err(arena_error)?;
                *file.as_file_mut()? = updated;
                destination.write_from(&present, bytes)?;
                Ok(count as u64)
            },
            move || drop(release),
        )?;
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

    let changes_volume = options.create || options.truncate;
    let mut buffer = [0u8; MAX_PATH];
    let (base, new_rights, slots) = complete(process, |round| {
        let id = round.handles.get(base_handle, directory(needed | rights))?;
        let (_, held, _) = round.handles.resolve(base_handle)?;
        let new_rights = task::copied_rights(version, held, rights);
        let source = round.memory.check(round.arena, &source)?;
        if changes_volume
            && round.memory.must_wait()
            && !(round.arena.has_free_slot() && round.handles.has_free_slot())
        {
            return Err(AxiomError::OutOfMemory.into());
        }
        let present = round.memory.ready()?;

        source.read_to(&present, &mut buffer)?;
        let base = Held::take(round.arena, id)?;
        let slots = if changes_volume {
            let reservation = OpenSlots::reserve(round.arena, round.handles);
            Some(reservation.inspect_err(|_| drop_reference(round.arena, id))?)
        } else {
            None
        };
        Ok((base, new_rights, slots))
    })?;
    let base = Held::new(base);
    #[cfg(feature = "test-smp-files")]
    crate::tests::smp_files::at(crate::tests::smp_files::Point::OpenReserved);

    let turn = Turn::take(Target::Disk);
    let opened = turn.as_ref().map_err(|&error| error).and_then(|_| {
        let path = buffer
            .get(..source.len())
            .ok_or(AxiomError::InvalidArgument)?;
        filesystem::on_disk(|fs| vfs::open(fs, Location::new(base.node(), path), options))
    });
    let (node, kind) = match opened {
        Ok(opened) => opened,
        Err(error) => {
            if let Some(slots) = slots {
                slots.cancel(process);
            }
            return Err(error.into());
        }
    };
    #[cfg(feature = "test-smp-files")]
    crate::tests::smp_files::at(crate::tests::smp_files::Point::OpenPinned);

    let object = match kind {
        vfs::NodeKind::File => {
            let mut description = OpenFile::new(node, options);
            if changes_volume {
                description.mark_written();
            }
            Object::File(File {
                description,
                turn_owner: None,
            })
        }
        vfs::NodeKind::Directory => Object::Directory(node),
    };
    let access = Access::new(object.kind(), new_rights);
    let handle = match slots {
        Some(slots) => slots.finish(process, (access, object)),
        None => with_own_handles(process, |arena, handles| {
            handles.get(base_handle, directory(needed | rights))?;
            let id = arena.insert(object).map_err(arena_error)?;
            handles
                .insert(access, id)
                .inspect_err(|_| drop_reference(arena, id))
        }),
    };
    match handle {
        Ok(handle) => Ok(u64::from(handle.to_raw())),
        Err(error) => {
            // A marked open can leave its create or truncate in place. Close
            // the pin and sync before another caller takes this same turn.
            let cleanup = filesystem::on_disk(|fs| {
                fs.close(node);
                if changes_volume {
                    fs.sync(node)?;
                }
                Ok(())
            });
            drop(turn);
            if let Err(cause) = cleanup {
                crate::console::log(format_args!("objects: sync on close failed: {cause:?}\n"));
            }
            Err(error.into())
        }
    }
}

/// Slot tokens live from the last validation round to the disk result.
#[must_use = "fill or cancel both open reservations"]
struct OpenSlots {
    object: Reservation,
    handle: Handle,
}

impl OpenSlots {
    fn reserve(arena: &mut ObjectArena, handles: &mut ProcessHandles) -> Result<Self, AxiomError> {
        let mut reserved = [None];
        handles.reserve(&mut reserved)?;
        let [Some(handle)] = reserved else {
            panic!("an open needs one reserved handle");
        };
        let object = arena.reserve().map_err(arena_error).inspect_err(|_| {
            handles.cancel_reserved(handle);
        })?;

        Ok(Self { object, handle })
    }

    fn fill(
        self,
        (arena, handles): (&mut ObjectArena, &mut ProcessHandles),
        (access, object): (Access, Object),
    ) -> Handle {
        let id = arena.fill_reserved(self.object, object);
        handles.fill_reserved(self.handle, (access, id))
    }

    fn cancel_in(self, arena: &mut ObjectArena, handles: &mut ProcessHandles) {
        handles.cancel_reserved(self.handle);
        arena.cancel_reserved(self.object);
    }

    fn cancel(self, process: ObjectId) {
        self.in_table(process, |slots, arena, handles| {
            slots.cancel_in(arena, handles);
        });
    }

    fn finish(self, process: ObjectId, entry: (Access, Object)) -> Result<Handle, AxiomError> {
        #[cfg(feature = "test-smp-holds")]
        crate::tests::smp_holds::at(crate::tests::smp_holds::Point::Hold);

        self.in_table(process, |slots, arena, handles| {
            if scheduler::is_marked() {
                slots.cancel_in(arena, handles);
                return Err(AxiomError::NotFound);
            }
            Ok(slots.fill((arena, handles), entry))
        })
    }

    fn in_table<R>(
        self,
        process: ObjectId,
        f: impl FnOnce(Self, &mut ObjectArena, &mut ProcessHandles) -> R,
    ) -> R {
        objects::with_objects(|arena, _| {
            let result =
                task::with_handles_taken::<_, AxiomError>(arena, process, |arena, handles| {
                    Ok(f(self, arena, handles))
                });
            let Ok(result) = result else {
                panic!("an open reservation outlived its running process");
            };
            result
        })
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
    let file_ref = take_file(process, handle, Rights::NONE)?;
    let seek = Seek {
        whence: Whence::try_from(whence)?,
        delta: offset.cast_signed(),
    };

    let _turn = file_ref.file_turn()?;
    let mut description = file_ref.description()?;
    let offset = description.seek_with_size(seek, |node| with_fs(|fs| Ok(fs.stat(node)?.size)))?;

    with_own_handles(process, |arena, handles| {
        let id = handles.get(handle, file(Rights::NONE))?;
        *arena.get_mut(id).map_err(arena_error)?.as_file_mut()? = description;
        Ok(())
    })?;
    Ok(offset)
}

/// `truncate(file, length)`.
pub(super) fn truncate(process: ObjectId, handle: u64, length: u64) -> Result<u64, CallError> {
    let handle = user_handle(handle)?;
    let file = take_file(process, handle, Rights::WRITE)?;
    let _turn = file.file_turn()?;
    let mut description = file.description()?;
    let node = file.node();
    loop {
        let prepared = with_fs(|fs| {
            description.mark_written();
            file.store(description)?;
            if let Some((volume, local)) = fs.on_second(node) {
                if let Some(growth) = volume.begin_resize(local, length)? {
                    return Ok(Some(growth));
                }
            } else {
                fs.truncate(node, length)?;
            }
            sync_resize(fs, node)?;
            Ok(None)
        })?;

        let Some(mut growth) = prepared else {
            return Ok(0);
        };
        if finish_growth(node, &mut growth)? == GrowthStep::Done {
            return Ok(0);
        }
    }
}

/// Gives up the disk turn between parts while keeping the file turn. A mark
/// during that gap must cancel the staged chain before the caller can stop.
fn finish_growth(node: NodeId, growth: &mut Growth) -> Result<GrowthStep, AxiomError> {
    loop {
        scheduler::yield_now();

        let mut published = false;
        let result = with_fs(|fs| {
            let (volume, _) = fs.on_second(node).ok_or(AxiomError::NotFound)?;
            let step = volume.grow_step(growth)?;
            if step == GrowthStep::Done {
                published = true;
                sync_resize(fs, node)?;
            }
            Ok(step)
        });
        match result {
            Ok(GrowthStep::More) => {
                #[cfg(feature = "test-smp-files")]
                crate::tests::smp_files::at(crate::tests::smp_files::Point::GrowTurn);
            }
            Ok(GrowthStep::Done) => return result,
            Ok(GrowthStep::Restart) | Err(_) => {
                if !published {
                    let cleanup = cancel_growth(node, growth);
                    return result.and_then(|step| cleanup.map(|()| step));
                }
                return result;
            }
        }
    }
}

fn cancel_growth(node: NodeId, growth: &mut Growth) -> Result<(), AxiomError> {
    loop {
        let turn = Turn::cleanup();
        let step = filesystem::on_disk(|fs| {
            let (volume, _) = fs.on_second(node).ok_or(AxiomError::NotFound)?;
            volume.cancel_growth(growth)
        })?;
        if step == GrowthStep::Done {
            return Ok(());
        }
        drop(turn);
        scheduler::yield_now();
    }
}

fn sync_resize(fs: &mut Namespace, node: NodeId) -> Result<(), AxiomError> {
    #[cfg(feature = "test-smp-files")]
    crate::tests::smp_files::at(crate::tests::smp_files::Point::Changed);
    fs.sync(node)
}

/// Takes the description behind the caller's `handle`, for a call without a
/// buffer.
fn take_file(process: ObjectId, handle: Handle, rights: Rights) -> Result<Held, CallError> {
    let taken = complete(process, |round| {
        let id = round.handles.get(handle, file(rights))?;
        Held::take(round.arena, id)
    })?;
    Ok(Held::new(taken))
}

/// `sync(handle)`: any file or directory handle with `WRITE`.
pub(super) fn sync(process: ObjectId, handle: u64) -> Result<u64, AxiomError> {
    let handle = user_handle(handle)?;
    with_own_handles(process, |_, handles| {
        file_or_directory(handles, handle, Rights::WRITE)
    })?;
    with_fs(|fs| filesystem::sync_volume(fs)).map(|()| 0)
}

/// Changes the namespace and syncs the change before the call returns.
fn synced(change: impl FnOnce(&mut Namespace) -> Result<(), AxiomError>) -> Result<u64, CallError> {
    with_fs(|fs| {
        change(fs)?;
        #[cfg(feature = "test-smp-files")]
        crate::tests::smp_files::at(crate::tests::smp_files::Point::Changed);
        filesystem::sync_volume(fs)
    })?;
    Ok(0)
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
            Held::take(round.arena, id)
        })?);

        let record = with_fs(|fs| fs.stat(node.node()))?.encode();
        drop(node);

        let done = attempt(
            process,
            |round| {
                find(round.handles)?;
                deliver(round, &destination, &record)
            },
            || {},
        )?;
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
            Held::take(round.arena, id)
        })?);

        let mut name = [0u8; MAX_NAME];
        let entry = with_fs(|fs| fs.readdir(Position::new(node.node(), index), &mut name))?;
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

        let done = attempt(
            process,
            |round| {
                round.handles.get(handle, directory(Rights::READ))?;
                deliver(round, &destination, bytes)
            },
            || {},
        )?;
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
) -> Result<(Held, &[u8]), CallError> {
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
        Held::take(round.arena, id)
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
    synced(|fs| vfs::mkdir(fs, base.node(), path))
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
    synced(|fs| vfs::unlink(fs, base.node(), path))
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
    synced(|fs| vfs::rmdir(fs, base.node(), path))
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
        Held::take(round.arena, id)
    })?);

    let from = from_buffer
        .get(..from_source.len())
        .ok_or(AxiomError::InvalidArgument)?;
    let to = to_buffer
        .get(..to_source.len())
        .ok_or(AxiomError::InvalidArgument)?;
    let at = Rename {
        base: base.node(),
        from,
        to,
    };
    synced(|fs| vfs::rename(fs, at))
}
