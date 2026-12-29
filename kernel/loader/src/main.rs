//! Axiom's UEFI loader. The firmware entry and the kernel use separate ABIs.

#![no_std]
#![no_main]
#![expect(
    unsafe_code,
    reason = "firmware services, page ownership, ARM64 entry and cache maintenance"
)]

mod aarch64;
mod firmware;
mod pages;

use boot_handoff::BootHandoff;
use core::fmt::{self, Write};
use core::panic::PanicInfo;
use loader_core::{ElfError, Image, MAX_FILE_BYTES};
use pages::{KernelPages, Pages};
use uefi::boot::{self, MemoryType};
use uefi::proto::media::file::{File, FileAttribute, FileInfo, FileMode, RegularFile};
use uefi::{Status, cstr16, entry};

const KERNEL_PATH: &str = "\\axiom\\kernel";

fn report_failure(step: &str, detail: fmt::Arguments<'_>) {
    if firmware::has_stdout() {
        uefi::system::with_stdout(|out| {
            // Console I/O is best effort. The caller still returns the error.
            let _output = writeln!(out, "Axiom loader: {step} {KERNEL_PATH}: {detail}");
        });
    }
}

fn report_firmware_failure(step: &str, status: Status) -> Status {
    report_failure(step, format_args!("{status:?}"));
    if status.is_error() {
        status
    } else {
        Status::LOAD_ERROR
    }
}

fn report_elf_failure(step: &str, error: ElfError) -> Status {
    report_failure(step, format_args!("{error}"));
    Status::LOAD_ERROR
}

trait FirmwareResult<T> {
    /// Reports the primary failure while this scope still owns its resources.
    fn at(self, step: &str) -> Result<T, Status>;
}

impl<T, D: fmt::Debug> FirmwareResult<T> for uefi::Result<T, D> {
    fn at(self, step: &str) -> Result<T, Status> {
        self.map_err(|error| report_firmware_failure(step, error.status()))
    }
}

#[entry]
fn main() -> Status {
    match boot_kernel() {
        Err(status) => status,
        Ok(never) => match never {},
    }
}

fn boot_kernel() -> Result<core::convert::Infallible, Status> {
    if !aarch64::is_el1() {
        return Err(report_firmware_failure(
            "require EL1 for",
            Status::UNSUPPORTED,
        ));
    }

    let (kernel, entry) = prepare_kernel()?;
    let handoff =
        Pages::allocate(MemoryType::LOADER_DATA, boot::PAGE_SIZE).at("allocate handoff for")?;
    let record = handoff.pointer().cast::<BootHandoff>();

    // SAFETY: this fresh loader-data allocation starts on a page boundary
    // and has room for the entire initialized record.
    unsafe { record.write(BootHandoff::V0) };

    firmware::exit_boot_services()?;
    // Boot services have ended. Neither allocation can be freed through them.
    core::mem::forget(kernel);
    core::mem::forget(handoff);

    // SAFETY: the validated kernel entry is executable, the handoff page
    // belongs to the kernel now, and firmware has left its EL1 mapping active.
    unsafe { aarch64::enter_kernel(entry, record) }
}

fn prepare_kernel() -> Result<(KernelPages, usize), Status> {
    let mut file = read_kernel()?;
    let image =
        Image::parse(file.bytes()).map_err(|error| report_elf_failure("validate", error))?;

    let mut kernel = KernelPages::allocate(image.image_bytes()).at("allocate kernel pages for")?;
    let address = kernel.address();
    let entry = image
        .load(kernel.bytes(), address)
        .map_err(|error| report_elf_failure("load", error))?;

    aarch64::sync_caches(kernel.bytes());
    kernel.protect(&image)?;

    Ok((kernel, entry))
}

fn read_kernel() -> Result<Pages, Status> {
    #[repr(align(8))]
    struct InfoBuffer([u8; 1024]);

    let mut fs = boot::get_image_file_system(boot::image_handle()).at("open loader volume for")?;
    let mut root = fs.open_volume().at("open volume root for")?;
    let file = root
        .open(
            cstr16!("\\axiom\\kernel"),
            FileMode::Read,
            FileAttribute::empty(),
        )
        .at("open")?;
    if !file.is_regular_file().at("check file type for")? {
        return Err(report_firmware_failure(
            "open regular file",
            Status::LOAD_ERROR,
        ));
    }
    // SAFETY: the firmware confirmed that this open handle is a regular file.
    let mut file = unsafe { RegularFile::new(file) };

    let mut info = InfoBuffer([0; 1024]);
    let len = file
        .get_info::<FileInfo>(&mut info.0)
        .at("size")?
        .file_size();
    let len = usize::try_from(len)
        .ok()
        .filter(|len| (1..=MAX_FILE_BYTES).contains(len))
        .ok_or_else(|| report_firmware_failure("size", Status::BAD_BUFFER_SIZE))?;

    let mut copy = Pages::allocate(MemoryType::LOADER_DATA, len).at("allocate file buffer for")?;
    if file.read(copy.bytes()).at("read")? != len {
        return Err(report_firmware_failure(
            "read complete",
            Status::END_OF_FILE,
        ));
    }

    Ok(copy)
}

#[panic_handler]
fn panic(_: &PanicInfo<'_>) -> ! {
    firmware::reset(Status::ABORTED)
}
