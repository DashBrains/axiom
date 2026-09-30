//! Static ELF loading from the boot ramdisk (M8; ADR 0010; invariants
//! U10–U12).
//!
//! `process::spawn` validates the whole image with `elf-check` before
//! allocating anything. It then maps each segment page by page (R+X, R, or
//! R+W+NX) into the new address space, copies the file bytes and leaves the
//! rest zeroed (BSS), and maps the guarded user stack. The program runs, once
//! started, with a WRITE-only console handle in `rdi`.

use abi::{AxiomError, Handle, Rights, user};
use bootloader_api::BootInfo;
use elf_check::{ElfError, LoadPlan, Permissions, Policy, Segment};
use spin::Once;

use crate::arch::paging::UserPage;
#[cfg(feature = "qemu-test")]
use crate::arch::ring3::UserReturn;
use crate::memory;
use crate::process::{self, ProgramImage};
use crate::usermode;
#[cfg(feature = "qemu-test")]
use crate::usermode::UserContext;

/// Largest number of pages a program's segments may use.
pub const MAX_PROGRAM_PAGES: u64 = 48;

/// Why a program could not be loaded.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LoadError {
    /// The bootloader delivered no ramdisk.
    NoProgram,
    /// The image failed validation; nothing was mapped.
    Invalid(ElfError),
    /// Mapping failed (for example, out of frames); partial mappings were
    /// torn down.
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
pub fn init(boot_info: &'static BootInfo) {
    let (Some(address), length) = (boot_info.ramdisk_addr.into_option(), boot_info.ramdisk_len)
    else {
        return;
    };
    let Ok(length) = usize::try_from(length) else {
        return;
    };
    // SAFETY: the bootloader mapped `[address, address + length)` read/write
    // in the kernel's half and reports its frames as non-usable, so the frame
    // allocator never hands them out and the mapping lives as long as the
    // kernel. The kernel only ever reads it (U10).
    let ramdisk = unsafe {
        core::slice::from_raw_parts(core::ptr::with_exposed_provenance(address as usize), length)
    };
    RAMDISK.call_once(|| ramdisk);
}

/// The boot ramdisk: the `user-hello` ELF image.
pub fn ramdisk() -> Option<&'static [u8]> {
    RAMDISK.get().copied()
}

/// Where programs may be loaded: the user window, except the stack and its
/// guard page.
pub fn policy() -> Policy<'static> {
    static RESERVED: [(u64, u64); 1] = [usermode::STACK_REGION];
    Policy {
        window_start: user::WINDOW_START,
        window_end: user::WINDOW_END,
        reserved: &RESERVED,
        max_pages: MAX_PROGRAM_PAGES,
    }
}

/// Validates `image` and spawns it as a process (not yet run). Returns the
/// process and its entry point (test kernels).
#[cfg(feature = "qemu-test")]
pub fn load(image: &[u8]) -> Result<(UserContext, u64), LoadError> {
    let plan = elf_check::validate(image, &policy()).map_err(LoadError::Invalid)?;
    let process = process::spawn(ProgramImage::Elf(image), &[])?;
    Ok((UserContext::from_process(process), plan.entry))
}

/// Maps every segment of a validated `plan` into the address space `root`.
pub fn map_segments(root: u64, image: &[u8], plan: &LoadPlan) -> Result<(), LoadError> {
    for segment in plan.segments() {
        map_segment(root, image, segment)?;
    }
    Ok(())
}

fn map_segment(root: u64, image: &[u8], segment: &Segment) -> Result<(), LoadError> {
    let kind = match segment.permissions {
        Permissions::ReadExecute => UserPage::Code,
        Permissions::Read => UserPage::ReadOnly,
        Permissions::ReadWrite => UserPage::Data,
    };
    let (first, end) = segment.pages();
    let file_end = segment.vaddr + segment.filesz;
    let mut page = first;
    while page < end {
        let page_end = page + user::PAGE_SIZE;
        // The part of this page backed by file bytes; the rest stays zero.
        let start = segment.vaddr.max(page);
        let stop = file_end.min(page_end);
        memory::map_user_page(root, page, kind, |bytes| {
            if start < stop {
                let source = segment.file_offset + (start - segment.vaddr);
                let length = stop - start;
                let from = image.get(source as usize..(source + length) as usize);
                let to = bytes.get_mut((start - page) as usize..(stop - page) as usize);
                if let (Some(from), Some(to)) = (from, to) {
                    to.copy_from_slice(from);
                }
            }
        })
        .map_err(|error| LoadError::Map(error.into()))?;
        page = page_end;
    }
    Ok(())
}

/// Spawns the ramdisk program with a WRITE-only console handle and starts
/// it. Returns the kernel's process handle; the caller reaps and closes it.
pub fn start_ramdisk_program() -> Result<Handle, LoadError> {
    let image = ramdisk().ok_or(LoadError::NoProgram)?;
    let process = spawn_with_console(image)?;
    if let Err(error) = process::start(process) {
        let _ = process::close(process);
        return Err(LoadError::Map(error));
    }
    Ok(process)
}

/// Loads the ramdisk program and runs it with a WRITE-only console handle
/// (test kernels).
#[cfg(feature = "qemu-test")]
pub fn run_ramdisk_program() -> Result<UserReturn, LoadError> {
    let image = ramdisk().ok_or(LoadError::NoProgram)?;
    run_image(image)
}

/// Spawns `image` with a WRITE-only console handle, waits for it, and
/// destroys it (test kernels).
#[cfg(feature = "qemu-test")]
pub fn run_image(image: &[u8]) -> Result<UserReturn, LoadError> {
    let process = spawn_with_console(image)?;
    let context = UserContext::from_process(process);
    let result = process::wait(process);
    drop(context);
    Ok(result?)
}

fn spawn_with_console(image: &[u8]) -> Result<Handle, LoadError> {
    let console = crate::objects::boot_handles()
        .ok_or(LoadError::Map(AxiomError::Busy))?
        .console;
    process::spawn(ProgramImage::Elf(image), &[(console, Rights::WRITE)])
}
