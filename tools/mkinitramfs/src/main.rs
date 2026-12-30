//! Packs user programs into Axiom's initramfs archive.
//!
//! Usage: `mkinitramfs <output> [--archived <name>] ... <name>=<elf> ...`
//!
//! Every file must pass `elf-check` under the kernel's loading policy
//! (the user window, minus the stack region; at most
//! `abi::process::MAX_PROGRAM_PAGES` pages), so a program that the kernel
//! would refuse never reaches an image. Every file must also record its
//! kernel ABI version, although the kernel loads a program without one as
//! 1.0. Only a program from a released archive has a reason to lack it, and
//! `--archived` names each of those. The output is canonical: the same
//! inputs always produce the same bytes.

use std::path::Path;
use std::process::ExitCode;

use abi::{process, user, version};
use elf_check::Policy;

const USAGE: &str = "usage: mkinitramfs <output> [--archived <name>] ... <name>=<elf> ...";

/// The kernel's loading policy (`loader::policy`).
fn policy() -> Policy<'static> {
    static RESERVED: [(u64, u64); 1] = [process::STACK_REGION];
    Policy {
        kernel_abi: version::CURRENT,
        window_start: user::WINDOW_START,
        window_end: user::WINDOW_END,
        reserved: &RESERVED,
        max_pages: process::MAX_PROGRAM_PAGES,
    }
}

/// What to pack.
#[derive(Default)]
struct Manifest {
    /// Every program: its name and its ELF image.
    files: Vec<(String, Vec<u8>)>,
    /// The names of the programs that may lack an ABI version note.
    archived: Vec<String>,
}

/// Refuses a program the kernel would not load, and a program without an ABI
/// version note unless it is `archived`.
fn check_program(manifest: &Manifest, name: &str, bytes: &[u8]) -> Result<(), String> {
    let plan = elf_check::validate(bytes, &policy())
        .map_err(|error| format!("{name}: not a loadable program: {error}"))?;
    let is_archived = manifest.archived.iter().any(|archived| archived == name);
    if plan.abi_note.is_none() && !is_archived {
        return Err(format!(
            "{name}: no ABI version note; its linker script must keep `.note.axiom`"
        ));
    }
    if bytes.len() as u64 > process::MAX_PROGRAM_BYTES {
        return Err(format!(
            "{name}: larger than {} bytes",
            process::MAX_PROGRAM_BYTES
        ));
    }

    Ok(())
}

/// Validates every program and builds the archive.
fn pack(manifest: &Manifest) -> Result<Vec<u8>, String> {
    for archived in &manifest.archived {
        if !manifest.files.iter().any(|(name, _)| name == archived) {
            return Err(format!("--archived {archived}: no such program"));
        }
    }
    for (name, bytes) in &manifest.files {
        check_program(manifest, name, bytes)?;
    }

    let refs: Vec<(&str, &[u8])> = manifest
        .files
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

    let mut manifest = Manifest::default();
    let mut specs = specs.iter();
    while let Some(spec) = specs.next() {
        if spec == "--archived" {
            manifest.archived.push(specs.next().ok_or(USAGE)?.clone());
            continue;
        }
        let (name, path) = spec.split_once('=').ok_or(USAGE)?;
        let bytes = std::fs::read(path).map_err(|error| format!("{path}: {error}"))?;
        manifest.files.push((name.to_owned(), bytes));
    }

    let archive = pack(&manifest)?;
    std::fs::write(Path::new(output), &archive).map_err(|error| format!("{output}: {error}"))?;
    eprintln!(
        "mkinitramfs: {} programs, {} bytes -> {output}",
        manifest.files.len(),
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
    use abi::version::{LEGACY, Version};

    use super::*;

    /// A program of one executable page, with `note` as its version note.
    fn program(note: Option<Version>) -> Vec<u8> {
        const HEADERS: usize = 64 + 2 * 56;
        let base = user::WINDOW_START + 0x1000_0000;
        let mut bytes = Vec::new();
        bytes.extend(b"\x7fELF\x02\x01\x01");
        bytes.resize(16, 0);
        for field in [2u16, 62, 1, 0] {
            bytes.extend(field.to_le_bytes());
        }
        for field in [base + 0x1000, 64, 0] {
            bytes.extend(field.to_le_bytes());
        }
        for field in [0u16, 0, 64, 56, if note.is_some() { 2 } else { 1 }, 0, 0, 0] {
            bytes.extend(field.to_le_bytes());
        }
        // PT_LOAD, readable and executable.
        segment(
            &mut bytes,
            (1, 5),
            [0x1000, base + 0x1000, 0, 16, 16, 0x1000],
        );
        // PT_NOTE.
        segment(&mut bytes, (4, 4), [HEADERS as u64, 0, 0, 28, 28, 4]);
        assert_eq!(bytes.len(), HEADERS);
        if let Some(Version { major, minor }) = note {
            for field in [6u32, 8, 1] {
                bytes.extend(field.to_le_bytes());
            }
            bytes.extend(b"Axiom\0\0\0");
            bytes.extend(major.to_le_bytes());
            bytes.extend(minor.to_le_bytes());
            bytes.extend([0; 4]);
        }
        bytes.resize(0x1010, 0x90);
        bytes
    }

    fn segment(bytes: &mut Vec<u8>, (kind, flags): (u32, u32), fields: [u64; 6]) {
        bytes.extend(kind.to_le_bytes());
        bytes.extend(flags.to_le_bytes());
        for field in fields {
            bytes.extend(field.to_le_bytes());
        }
    }

    fn one_program(name: &str, bytes: Vec<u8>) -> Manifest {
        Manifest {
            files: vec![(name.into(), bytes)],
            archived: Vec::new(),
        }
    }

    #[test]
    fn programs_with_a_served_version_pack() {
        for version in [version::CURRENT, LEGACY] {
            pack(&one_program("hello", program(Some(version)))).unwrap();
        }
    }

    #[test]
    fn a_program_without_a_note_packs_only_when_archived() {
        let mut manifest = one_program("hello", program(None));
        let error = pack(&manifest).unwrap_err();
        assert!(error.starts_with("hello: no ABI version note"), "{error}");

        manifest.archived.push("hello".into());
        pack(&manifest).unwrap();

        manifest.archived.push("other".into());
        let error = pack(&manifest).unwrap_err();
        assert_eq!(error, "--archived other: no such program");
    }

    #[test]
    fn a_program_for_another_version_is_refused_even_when_archived() {
        let later = Version::new(version::CURRENT.major, version::CURRENT.minor + 1);
        let mut manifest = one_program("hello", program(Some(later)));
        manifest.archived.push("hello".into());

        let error = pack(&manifest).unwrap_err();
        assert!(
            error.contains(&format!("built for kernel ABI {later}")),
            "{error}"
        );
    }

    #[test]
    fn non_elf_files_are_refused() {
        let error = pack(&one_program("notes", b"hello".to_vec())).unwrap_err();
        assert!(
            error.starts_with("notes: not a loadable program"),
            "{error}"
        );
    }

    #[test]
    fn an_empty_set_packs() {
        let archive = pack(&Manifest::default()).unwrap();
        assert!(initramfs::Archive::parse(&archive).unwrap().is_empty());
    }

    #[test]
    fn the_policy_matches_the_kernel_layout() {
        let policy = policy();
        assert_eq!(policy.reserved, [process::STACK_REGION]);
        assert_eq!(policy.max_pages, process::MAX_PROGRAM_PAGES);
    }
}
