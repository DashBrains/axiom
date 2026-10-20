//! Host-side tool that wraps the kernel ELF into a UEFI-bootable disk image.
//!
//! Usage: `boot-image <kernel-elf> <output-image> [--ramdisk <file>]`
//!
//! With `--ramdisk`, the bootloader loads `<file>` into memory and reports it
//! to the kernel in `BootInfo`.

use std::ffi::OsString;
use std::path::PathBuf;
use std::process::ExitCode;

const USAGE: &str = "usage: boot-image <kernel-elf> <output-image> [--ramdisk <file>]";

/// What to build: the kernel, where to write the image, and an optional
/// ramdisk for the bootloader to load.
struct Request {
    kernel: PathBuf,
    output: PathBuf,
    ramdisk: Option<PathBuf>,
}

impl Request {
    /// Reads the command line, or `None` if it does not match the usage.
    fn parse(args: &[OsString]) -> Option<Self> {
        match args {
            [kernel, output] => Some(Self {
                kernel: kernel.into(),
                output: output.into(),
                ramdisk: None,
            }),
            [kernel, output, flag, ramdisk] if flag == "--ramdisk" => Some(Self {
                kernel: kernel.into(),
                output: output.into(),
                ramdisk: Some(ramdisk.into()),
            }),
            _ => None,
        }
    }
}

fn write_image(request: &Request) -> Result<(), String> {
    let mut boot = bootloader::UefiBoot::new(&request.kernel);
    if let Some(ramdisk) = &request.ramdisk {
        boot.set_ramdisk(ramdisk);
    }

    boot.create_disk_image(&request.output).map_err(|error| {
        format!(
            "failed to build UEFI image from {}: {error:#}",
            request.kernel.display()
        )
    })
}

fn main() -> ExitCode {
    let args: Vec<OsString> = std::env::args_os().skip(1).collect();
    let Some(request) = Request::parse(&args) else {
        eprintln!("{USAGE}");
        return ExitCode::from(2);
    };

    if let Err(message) = write_image(&request) {
        eprintln!("error: {message}");
        return ExitCode::FAILURE;
    }

    println!("wrote UEFI image {}", request.output.display());
    ExitCode::SUCCESS
}
