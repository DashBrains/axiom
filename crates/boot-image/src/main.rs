//! Host-side tool that wraps the kernel ELF into a UEFI-bootable disk image.
//!
//! Usage: `boot-image <kernel-elf> <output-image> [--ramdisk <file>]`
//!
//! With `--ramdisk`, the bootloader loads `<file>` into memory and reports it
//! to the kernel in `BootInfo` (ADR 0010).

use std::path::PathBuf;
use std::process::ExitCode;

const USAGE: &str = "usage: boot-image <kernel-elf> <output-image> [--ramdisk <file>]";

fn main() -> ExitCode {
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    let (kernel, output, ramdisk) = match args.as_slice() {
        [kernel, output] => (kernel, output, None),
        [kernel, output, flag, ramdisk] if flag == "--ramdisk" => (kernel, output, Some(ramdisk)),
        _ => {
            eprintln!("{USAGE}");
            return ExitCode::from(2);
        }
    };
    let kernel = PathBuf::from(kernel);
    let output = PathBuf::from(output);

    let mut boot = bootloader::UefiBoot::new(&kernel);
    if let Some(ramdisk) = ramdisk {
        boot.set_ramdisk(&PathBuf::from(ramdisk));
    }
    match boot.create_disk_image(&output) {
        Ok(()) => {
            println!("wrote UEFI image {}", output.display());
            ExitCode::SUCCESS
        }
        Err(err) => {
            eprintln!(
                "error: failed to build UEFI image from {}: {err:#}",
                kernel.display()
            );
            ExitCode::FAILURE
        }
    }
}
