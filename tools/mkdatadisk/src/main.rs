//! Writes the disposable test data disk (see the library docs).
//!
//! Usage: `mkdatadisk <output>`. The output is the same on every run.

use std::process::ExitCode;

use mkdatadisk::{SECTOR_SIZE, SECTORS, sector};

/// The usage line's one argument: the output path, and nothing after it.
fn output_path(mut args: impl Iterator<Item = String>) -> Option<String> {
    let (Some(output), None) = (args.next(), args.next()) else {
        return None;
    };

    Some(output)
}

fn disk_image() -> Vec<u8> {
    let mut image = Vec::new();
    let mut bytes = [0u8; SECTOR_SIZE];

    for number in 0..SECTORS {
        sector(number, &mut bytes);
        image.extend_from_slice(&bytes);
    }

    image
}

fn main() -> ExitCode {
    let Some(output) = output_path(std::env::args().skip(1)) else {
        eprintln!("usage: mkdatadisk <output>");
        return ExitCode::FAILURE;
    };

    if let Err(error) = std::fs::write(&output, disk_image()) {
        eprintln!("mkdatadisk: {output}: {error}");
        return ExitCode::FAILURE;
    }

    ExitCode::SUCCESS
}
