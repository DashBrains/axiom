//! Host-side tool that wraps the kernel ELF into a UEFI-bootable disk image.
//!
//! Usage: `boot-image <kernel-elf> <output-image> [--ramdisk <file>]`
//!
//! With `--loader <file>`, write the ARM64 loader and kernel to a GPT ESP.
//!
//! With `--ramdisk`, the bootloader loads `<file>` into memory and reports it
//! to the kernel in `BootInfo`.

mod esp;

use std::ffi::OsString;
use std::path::PathBuf;
use std::process::ExitCode;

const USAGE: &str =
    "usage: boot-image <kernel-elf> <output-image> [--ramdisk <file> | --loader <file>]";

enum BootFiles {
    Legacy { ramdisk: Option<PathBuf> },
    Arm64 { loader: PathBuf },
}

/// What to build: the kernel, where to write the image, and an optional
/// ramdisk for the bootloader to load.
struct Request {
    kernel: PathBuf,
    output: PathBuf,
    boot: BootFiles,
}

impl Request {
    /// Reads the command line, or `None` if it does not match the usage.
    fn parse(args: &[OsString]) -> Option<Self> {
        match args {
            [kernel, output] => Some(Self {
                kernel: kernel.into(),
                output: output.into(),
                boot: BootFiles::Legacy { ramdisk: None },
            }),
            [kernel, output, flag, ramdisk] if flag == "--ramdisk" => Some(Self {
                kernel: kernel.into(),
                output: output.into(),
                boot: BootFiles::Legacy {
                    ramdisk: Some(ramdisk.into()),
                },
            }),
            [kernel, output, flag, loader] if flag == "--loader" => Some(Self {
                kernel: kernel.into(),
                output: output.into(),
                boot: BootFiles::Arm64 {
                    loader: loader.into(),
                },
            }),
            _ => None,
        }
    }
}

fn write_image(request: &Request) -> Result<(), String> {
    let result = match &request.boot {
        BootFiles::Legacy { ramdisk } => {
            let mut boot = bootloader::UefiBoot::new(&request.kernel);
            if let Some(ramdisk) = ramdisk {
                boot.set_ramdisk(ramdisk);
            }
            boot.create_disk_image(&request.output)
                .map_err(|error| format!("{error:#}"))
        }
        BootFiles::Arm64 { loader } => {
            esp::write(&request.output, loader, &request.kernel).map_err(|error| error.to_string())
        }
    };

    result.map_err(|error| {
        format!(
            "failed to build UEFI image from {}: {error}",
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
