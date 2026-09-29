//! Host-side tool that wraps the kernel ELF into a UEFI-bootable disk image.
//!
//! Usage: `boot-image <kernel-elf> <output-image>`

use std::path::PathBuf;
use std::process::ExitCode;

fn main() -> ExitCode {
    let mut args = std::env::args_os().skip(1);
    let (Some(kernel), Some(output), None) = (args.next(), args.next(), args.next()) else {
        eprintln!("usage: boot-image <kernel-elf> <output-image>");
        return ExitCode::from(2);
    };
    let kernel = PathBuf::from(kernel);
    let output = PathBuf::from(output);

    match bootloader::UefiBoot::new(&kernel).create_disk_image(&output) {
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
