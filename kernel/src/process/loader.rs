//! Programs: the boot archive, loading from files, and starting programs
//! (invariants U10–U12, R1–R3).
//!
//! - **Boot archive:** the bootloader delivers the initramfs archive as the
//!   ramdisk. `install_boot_programs` parses it strictly and copies each
//!   program that passes `elf-check` into `/bin` in the RAM file system,
//!   skipping (and reporting) any that do not.
//! - **Loading:** programs are loaded from files. `read_program` copies a
//!   file into a bounded heap buffer; `process::create` validates it with
//!   `elf-check` before allocating anything, then makes each segment a memory
//!   object of its own, copies the file bytes, leaves the rest zeroed (BSS),
//!   and maps it (R+X, R, or R+W+NX).
//! - **The kernel shell:** `start_program` spawns `/bin/<name>` with the
//!   console and the root directory.

use alloc::vec::Vec;

use abi::process::{MAX_PROGRAM_BYTES, NETWORK_SLOT, Name, SERVICES_SLOT};
use abi::{AxiomError, Handle, Rights, user};
pub(crate) use elf_check::program_policy as policy;
use elf_check::{ElfError, LoadPlan, Segment};
use initramfs::{Archive, ArchiveError};
use object_arena::ObjectId;
use spin::Once;
use vfs::{FileSystem, Location, NodeId, NodeKind, OpenOptions, Position};

use crate::console::{boot_log, println};
use crate::filesystem::{self, Namespace};
use crate::memory::{Pages, to_usize};
use crate::objects::{self, address_space, jobs::JobId};
#[cfg(feature = "qemu-test")]
use crate::process::UserReturn;
use crate::process::services::Service;
#[cfg(feature = "qemu-test")]
use crate::process::usermode::UserContext;
use crate::process::{self, GrantSource, NewProcess, ProgramImage};

/// Validates a program against [`policy`]. A program built for another ABI
/// version is reported on the console with both versions, because the caller
/// gets only an error code.
pub(super) fn check(image: &[u8]) -> Result<LoadPlan, LoadError> {
    elf_check::validate(image, &policy()).map_err(|error| {
        if matches!(error, ElfError::AbiMismatch { .. }) {
            println!("Axiom: program refused: {error}");
        }
        LoadError::Invalid(error)
    })
}

/// Why a program could not be loaded.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum LoadError {
    /// No program by that name.
    NotFound,
    /// The image failed validation; nothing was mapped.
    Invalid(ElfError),
    /// Reading, allocating, or mapping failed (for example, out of frames);
    /// partial work was undone.
    Map(AxiomError),
}

impl From<AxiomError> for LoadError {
    fn from(error: AxiomError) -> Self {
        Self::Map(error)
    }
}

/// The ramdisk as delivered by the bootloader (U10).
static RAMDISK: Once<&'static [u8]> = Once::new();

/// Records the boot ramdisk, if any. Runs once, at boot.
pub(crate) fn init(archive: Option<&'static [u8]>) {
    if let Some(bytes) = archive {
        RAMDISK.call_once(|| bytes);
    }
}

/// The boot ramdisk: the initramfs archive.
pub(crate) fn ramdisk() -> Option<&'static [u8]> {
    RAMDISK.get().copied()
}

/// A program in the boot archive, by name (test kernels).
#[cfg(feature = "qemu-test")]
pub(crate) fn boot_program(name: &str) -> Option<&'static [u8]> {
    Archive::parse(ramdisk()?).ok()?.get(name)
}

/// What `install` did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Installed {
    pub programs: usize,
    /// Entries that failed `elf-check` and were skipped.
    pub rejected: usize,
}

/// Why `install` did nothing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum InstallError {
    /// The archive itself is malformed.
    Archive(ArchiveError),
    /// The file system refused (for example, the directory exists or the
    /// data budget is exhausted).
    FileSystem(AxiomError),
}

/// Installs every valid program in `archive` as a file in the new
/// directory `directory` (beneath the root). The archive is parsed
/// completely before anything is created, so a malformed archive changes
/// nothing (R2).
pub(crate) fn install(archive: &[u8], directory: &[u8]) -> Result<Installed, InstallError> {
    let archive = Archive::parse(archive).map_err(InstallError::Archive)?;
    filesystem::with_fs(|fs| {
        let root = fs.root();
        vfs::mkdir(fs, root, directory)?;
        let options = OpenOptions {
            directory: true,
            ..OpenOptions::default()
        };
        let (dir, _) = vfs::open(fs, Location::new(root, directory), options)?;

        let mut installed = Installed {
            programs: 0,
            rejected: 0,
        };
        let mut result = Ok(());
        for entry in archive.entries() {
            if let Err(error) = elf_check::validate(entry.data, &policy()) {
                boot_log!("initramfs: {} rejected: {error:?}", entry.name);
                installed.rejected += 1;
                continue;
            }

            let at = Location::new(dir, entry.name.as_bytes());
            result = create_file(fs, at, entry.data);
            if result.is_err() {
                break;
            }
            installed.programs += 1;
        }
        fs.close(dir);

        result.map(|()| installed)
    })
    .map_err(InstallError::FileSystem)
}

fn create_file(fs: &mut Namespace, at: Location<'_>, data: &[u8]) -> Result<(), AxiomError> {
    let options = OpenOptions {
        create: true,
        exclusive: true,
        ..OpenOptions::default()
    };
    let (file, _) = vfs::open(fs, at, options)?;
    let written = fs.write(Position::new(file, 0), data).map(|_| ());
    fs.close(file);
    written
}

/// Installs the boot archive in `/bin` and reports the result. A missing or
/// malformed archive leaves the system running without programs.
pub(crate) fn install_boot_programs() {
    let Some(archive) = ramdisk() else {
        boot_log!("Axiom: no initramfs; /bin is empty");
        return;
    };
    match install(archive, b"bin") {
        Ok(installed) => boot_log!(
            "Axiom: initramfs: {} programs in /bin ({} rejected)",
            installed.programs,
            installed.rejected
        ),
        Err(error) => boot_log!("Axiom: initramfs rejected: {error:?}"),
    }
}

pub(crate) struct ProgramBytes {
    bytes: Vec<u8>,
    charge: Option<objects::jobs::Charge>,
}

impl core::ops::Deref for ProgramBytes {
    type Target = [u8];

    fn deref(&self) -> &[u8] {
        &self.bytes
    }
}

impl Drop for ProgramBytes {
    fn drop(&mut self) {
        drop(core::mem::take(&mut self.bytes));
        if let Some(charge) = self.charge.take() {
            objects::with_objects(|arena, _| arena.give_back(charge));
        }
    }
}

/// Copies a program file into a heap buffer. Files larger than any valid
/// program are refused before anything is allocated (`InvalidImage`).
pub(crate) fn read_program(job: JobId, node: NodeId) -> Result<ProgramBytes, AxiomError> {
    filesystem::with_fs(|fs| {
        let stat = fs.stat(node)?;
        if stat.kind != NodeKind::File {
            return Err(AxiomError::IsDirectory);
        }
        if stat.size > MAX_PROGRAM_BYTES {
            return Err(AxiomError::InvalidImage);
        }

        let size = to_usize(stat.size);
        let read = || {
            let mut image = Vec::new();
            crate::memory::heap::provision(size, || image.try_reserve_exact(size))
                .map_err(|_| AxiomError::OutOfMemory)?;
            image.resize(size, 0);
            if fs.read(Position::new(node, 0), &mut image)? != size {
                return Err(AxiomError::InvalidImage);
            }
            Ok(image)
        };
        if size == 0 {
            return Ok(ProgramBytes {
                bytes: read()?,
                charge: None,
            });
        }

        let reservation = objects::with_objects(|arena, _| arena.reserve_charge_in(job, size));
        let image = reservation.prepare(read)?;
        Ok(objects::with_objects(|arena, _| {
            let objects::jobs::Charged {
                value: bytes,
                charge,
            } = image.commit(arena);
            ProgramBytes {
                bytes,
                charge: Some(charge),
            }
        }))
    })
}

/// The image of `/bin/<name>`, read whole.
pub(crate) fn program_image(name: &str) -> Result<ProgramBytes, LoadError> {
    if !vfs::path::is_valid_name(name) {
        return Err(LoadError::NotFound);
    }

    let node = filesystem::with_fs(|fs| find_in_bin(fs, name))?.ok_or(LoadError::NotFound)?;
    let image = read_program(JobId::Root, node);
    filesystem::close(node);

    Ok(image?)
}

/// Opens the file `name` in `/bin`. A missing `/bin`, a missing name, or a
/// directory is `None`.
fn find_in_bin(fs: &mut Namespace, name: &str) -> Result<Option<NodeId>, AxiomError> {
    let bin = Location::new(fs.root(), b"bin");
    let bin = match vfs::open(fs, bin, OpenOptions::default()) {
        Ok((bin, _)) => bin,
        Err(AxiomError::NotFound) => return Ok(None),
        Err(error) => return Err(error),
    };

    let program = Location::new(bin, name.as_bytes());
    let found = vfs::open(fs, program, OpenOptions::default());
    fs.close(bin);

    match found {
        Ok((node, NodeKind::File)) => Ok(Some(node)),
        Ok((node, NodeKind::Directory)) => {
            fs.close(node);
            Ok(None)
        }
        Err(AxiomError::NotFound) => Ok(None),
        Err(error) => Err(error),
    }
}

/// Starts `/bin/<name>` with `args`, the console, and the root directory
/// (each with READ, WRITE, DUPLICATE, and TRANSFER so a shell can pass them on).
/// Returns the kernel's process handle; the caller reaps and closes it.
pub(crate) fn start_program(name: &str, args: &[u8]) -> Result<Handle, LoadError> {
    let image = program_image(name)?;
    let boot = objects::boot_handles().ok_or(LoadError::Map(AxiomError::Busy))?;
    let rights = Rights::READ | Rights::WRITE | Rights::DUPLICATE | Rights::TRANSFER;

    // The boot services' connect endpoints, if they run, go in
    // `SERVICES_SLOT` and `NETWORK_SLOT`: enough to send each a channel, and
    // to pass it on. Grants are positional, so the network service's follows
    // the counting service's.
    let reach = Rights::WRITE | Rights::DUPLICATE | Rights::TRANSFER;
    let mut grants = [
        (boot.console, rights),
        (boot.root, rights),
        (boot.root, rights),
        (boot.root, rights),
    ];
    let mut count = SERVICES_SLOT;
    if let Some(connect) = super::services::connect(Service::Counting) {
        grants[SERVICES_SLOT] = (connect, reach);
        count = NETWORK_SLOT;
        if let Some(connect) = super::services::connect(Service::Network) {
            grants[NETWORK_SLOT] = (connect, reach);
            count = NETWORK_SLOT + 1;
        }
    }

    let grants = grants.get(..count).unwrap_or_default();
    let process = process::spawn_kernel(NewProcess {
        image: ProgramImage::Elf(&image),
        name: Name::new(name).unwrap_or(Name::EMPTY),
        source: GrantSource::Kernel,
        grants,
        args,
    })?;
    process::start_owned(process)
}

/// Validates `image` and spawns it as a process (not yet run). Returns the
/// process and its entry point (test kernels).
#[cfg(feature = "qemu-test")]
pub(crate) fn load(image: &[u8]) -> Result<(UserContext, u64), LoadError> {
    let plan = elf_check::validate(image, &policy()).map_err(LoadError::Invalid)?;
    let process = process::spawn(ProgramImage::Elf(image), &[])?;
    Ok((UserContext::from_process(process), plan.entry))
}

/// Maps every segment of a validated `plan` into the address space `space`.
/// Each becomes a memory object that only its mapping holds.
pub(crate) fn map_segments(
    space: ObjectId,
    image: &[u8],
    plan: &LoadPlan,
) -> Result<(), LoadError> {
    let job = objects::with_objects(|arena, _| arena.owner_job(space));
    for segment in plan.segments() {
        map_segment((space, job), image, segment)?;
    }
    Ok(())
}

fn map_segment(
    (space, job): (ObjectId, JobId),
    image: &[u8],
    segment: &Segment,
) -> Result<(), LoadError> {
    let permissions = segment.permissions.mapping();
    let (first, end) = segment.pages();
    let bytes = segment.file_bytes(image).ok_or(AxiomError::InvalidImage)?;

    let mut pages =
        Pages::new_in(job, (end - first) / user::PAGE_SIZE).map_err(AxiomError::from)?;
    pages
        .write(segment.vaddr - first, bytes)
        .ok_or(AxiomError::InvalidImage)?;
    address_space::map_new_object(space, first, permissions, pages)?;
    Ok(())
}

/// Runs the boot archive's `hello` with a WRITE-only console handle (test
/// kernels).
#[cfg(feature = "qemu-test")]
pub(crate) fn run_boot_hello() -> Result<UserReturn, LoadError> {
    run_image(boot_program("hello").ok_or(LoadError::NotFound)?)
}

/// Spawns `image` with a WRITE-only console handle, waits for it, and
/// destroys it (test kernels).
#[cfg(feature = "qemu-test")]
pub(crate) fn run_image(image: &[u8]) -> Result<UserReturn, LoadError> {
    let console = objects::boot_handles()
        .ok_or(LoadError::Map(AxiomError::Busy))?
        .console;
    let process = process::spawn(ProgramImage::Elf(image), &[(console, Rights::WRITE)])?;
    let context = UserContext::from_process(process);
    let result = process::wait(process);
    drop(context);
    Ok(result?)
}
