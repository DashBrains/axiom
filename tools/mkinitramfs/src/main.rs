//! Packs user programs into Axiom's initramfs archive.
//!
//! Usage: `mkinitramfs <output> <name>=<elf> ...`
//!
//! Every file must pass `elf-check` under the kernel's loading policy
//! (the user window, minus the stack region; at most
//! `abi::process::MAX_PROGRAM_PAGES` pages), so a program that the kernel
//! would refuse never reaches an image. The output is canonical: the same
//! inputs always produce the same bytes.

use std::path::Path;
use std::process::ExitCode;

use abi::{process, user};
use elf_check::Policy;

const USAGE: &str = "usage: mkinitramfs <output> <name>=<elf> ...";

/// The kernel's loading policy (`loader::policy`).
fn policy() -> Policy<'static> {
    static RESERVED: [(u64, u64); 1] = [process::STACK_REGION];
    Policy {
        window_start: user::WINDOW_START,
        window_end: user::WINDOW_END,
        reserved: &RESERVED,
        max_pages: process::MAX_PROGRAM_PAGES,
    }
}

/// Refuses a program the kernel would not load.
fn check_program(name: &str, bytes: &[u8]) -> Result<(), String> {
    elf_check::validate(bytes, &policy())
        .map_err(|error| format!("{name}: not a loadable program: {error}"))?;
    if bytes.len() as u64 > process::MAX_PROGRAM_BYTES {
        return Err(format!(
            "{name}: larger than {} bytes",
            process::MAX_PROGRAM_BYTES
        ));
    }

    Ok(())
}

/// Validates every program and builds the archive.
fn pack(files: &[(String, Vec<u8>)]) -> Result<Vec<u8>, String> {
    for (name, bytes) in files {
        check_program(name, bytes)?;
    }

    let refs: Vec<(&str, &[u8])> = files
        .iter()
        .map(|(name, bytes)| (name.as_str(), bytes.as_slice()))
        .collect();
    let archive = initramfs::build(&refs).map_err(|error| format!("archive: {error}"))?;

    // Check the result the way the kernel will.
    initramfs::Archive::parse(&archive).map_err(|error| format!("archive: {error}"))?;

    Ok(archive)
}

fn run(args: &[String]) -> Result<(), String> {
    let (output, specs) = args.split_first().ok_or(USAGE)?;

    let mut files = Vec::new();
    for spec in specs {
        let (name, path) = spec.split_once('=').ok_or(USAGE)?;
        let bytes = std::fs::read(path).map_err(|error| format!("{path}: {error}"))?;
        files.push((name.to_owned(), bytes));
    }

    let archive = pack(&files)?;
    std::fs::write(Path::new(output), &archive).map_err(|error| format!("{output}: {error}"))?;
    eprintln!(
        "mkinitramfs: {} programs, {} bytes -> {output}",
        files.len(),
        archive.len()
    );

    Ok(())
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match run(&args) {
        Ok(()) => ExitCode::SUCCESS,
        Err(message) => {
            eprintln!("mkinitramfs: {message}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn non_elf_files_are_refused() {
        let error = pack(&[("notes".into(), b"hello".to_vec())]).unwrap_err();
        assert!(
            error.starts_with("notes: not a loadable program"),
            "{error}"
        );
    }

    #[test]
    fn an_empty_set_packs() {
        let archive = pack(&[]).unwrap();
        assert!(initramfs::Archive::parse(&archive).unwrap().is_empty());
    }

    #[test]
    fn the_policy_matches_the_kernel_layout() {
        let policy = policy();
        assert_eq!(policy.reserved, [process::STACK_REGION]);
        assert_eq!(policy.max_pages, process::MAX_PROGRAM_PAGES);
    }
}
