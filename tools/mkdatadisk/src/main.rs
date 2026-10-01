//! Writes the disposable test data disk (see the library docs).
//!
//! Usage: `mkdatadisk <output>`. The output is the same on every run.

use std::process::ExitCode;

use mkdatadisk::{SECTOR_SIZE, SECTORS, sector};

fn main() -> ExitCode {
    let mut args = std::env::args().skip(1);
    let (Some(output), None) = (args.next(), args.next()) else {
        eprintln!("usage: mkdatadisk <output>");
        return ExitCode::FAILURE;
    };
    let mut image = Vec::with_capacity(SECTORS as usize * SECTOR_SIZE);
    let mut bytes = [0u8; SECTOR_SIZE];
    for number in 0..SECTORS {
        sector(number, &mut bytes);
        image.extend_from_slice(&bytes);
    }
    if let Err(error) = std::fs::write(&output, &image) {
        eprintln!("mkdatadisk: {output}: {error}");
        return ExitCode::FAILURE;
    }
    ExitCode::SUCCESS
}
