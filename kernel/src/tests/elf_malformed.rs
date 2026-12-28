//! `test-elf-malformed`: corrupted copies of the real `hello` image are
//! rejected by the loader before anything is mapped, and the kernel keeps
//! running the valid image afterwards. The boot-time installer rejects
//! malformed archives without creating anything, and skips a malformed
//! program inside a valid archive.

#![expect(clippy::expect_used, reason = "a QEMU test case fails by panicking")]
#![expect(
    clippy::indexing_slicing,
    reason = "a QEMU test case fails by panicking"
)]

use alloc::vec::Vec;

use abi::AxiomError;
use elf_check::ElfError;
use initramfs::ArchiveError;

use crate::arch::user::UserReturn;
use crate::console::println;
use crate::filesystem;
use crate::memory;
use crate::process::loader::{self, InstallError, LoadError};

use super::to_usize;

const PROGRAM_HEADERS_OFFSET: usize = 32;
const PROGRAM_HEADER_SIZE: usize = 56;
const PT_LOAD: u32 = 1;

pub(super) fn run() {
    let image = loader::boot_program("hello").expect("hello in the boot archive");
    let first_load = first_load_header(image);
    let rodata_vaddr = nth_load_vaddr(image, 1);

    let mut rejected = 0;
    let mut check = |name: &str, corrupt: &dyn Fn(&mut Vec<u8>), expected: ElfError| {
        let mut copy = image.to_vec();
        corrupt(&mut copy);

        let before = memory::stats().expect("memory stats");
        assert_eq!(
            loader::run_image(&copy),
            Err(LoadError::Invalid(expected)),
            "{name}"
        );
        let after = memory::stats().expect("memory stats");
        assert_eq!(
            (after.frames_in_use, after.user_pages, after.address_spaces),
            (
                before.frames_in_use,
                before.user_pages,
                before.address_spaces
            ),
            "{name}: something was allocated or mapped"
        );

        rejected += 1;
        println!("elf-malformed: {name} rejected as {expected:?} ok");
    };

    check("bad magic", &|bytes| bytes[1] = b'X', ElfError::BadMagic);
    check(
        "truncated program headers",
        &|bytes| bytes.truncate(first_load + 10),
        ElfError::ProgramHeadersOutOfBounds,
    );
    check(
        "writable and executable segment",
        &|bytes| write_u32(bytes, first_load + 4, 7),
        ElfError::WritableAndExecutable,
    );
    check(
        "segment outside the user window",
        &|bytes| {
            write_u64(
                bytes,
                first_load + 16,
                crate::arch::testing::KERNEL_TEST_ADDRESS + 0x1_0000,
            )
        },
        ElfError::OutsideWindow,
    );
    check(
        "entry in a non-executable segment",
        &|bytes| write_u64(bytes, 24, rodata_vaddr),
        ElfError::EntryNotExecutable,
    );
    check(
        "shared object instead of an executable",
        &|bytes| bytes[16] = 3,
        ElfError::NotExecutable,
    );

    let archives = archives(image);

    // The valid image still loads and runs.
    assert_eq!(loader::run_boot_hello(), Ok(UserReturn::Exited(42)));
    println!(
        "test elf-malformed: {rejected} malformed images and {archives} malformed archives rejected, valid image still runs"
    );
}

/// Installs archives built here. Returns how many malformed ones were
/// rejected.
fn archives(image: &[u8]) -> usize {
    let mut bad_elf = image.to_vec();
    bad_elf[1] = b'X';
    let good = initramfs::build(&[("good", image), ("bad", &bad_elf)]).expect("build archive");

    let mut rejected = 0;
    let mut corruptions: [(&str, Vec<u8>, ArchiveError); 3] = [
        ("bad magic", good.clone(), ArchiveError::BadMagic),
        (
            "truncated",
            good[..good.len() - 16].to_vec(),
            ArchiveError::DataOutOfBounds,
        ),
        (
            "trailing bytes",
            [good.as_slice(), &[0; 16]].concat(),
            ArchiveError::TrailingBytes,
        ),
    ];
    corruptions[0].1[0] = b'X';

    for (name, bytes, expected) in &corruptions {
        let before = filesystem::usage();
        assert_eq!(
            loader::install(bytes, b"test-bin"),
            Err(InstallError::Archive(*expected)),
            "{name}"
        );
        assert_eq!(filesystem::usage(), before, "{name}: nothing was created");

        rejected += 1;
        println!("elf-malformed: archive with {name} rejected as {expected:?} ok");
    }

    // A valid archive installs its valid program and skips the bad one.
    assert_eq!(
        loader::install(&good, b"test-bin"),
        Ok(loader::Installed {
            programs: 1,
            rejected: 1
        })
    );

    let found = |name: &str| {
        filesystem::with_fs(|fs| {
            let root = vfs::FileSystem::root(fs);
            let dir = vfs::FileSystem::lookup(fs, root, "test-bin")?;
            vfs::FileSystem::lookup(fs, dir, name)
        })
        .is_ok()
    };
    assert!(found("good") && !found("bad"));
    println!(
        "elf-malformed: an archive's malformed program is skipped, the valid one installed ok"
    );

    assert_eq!(
        loader::install(&good, b"test-bin"),
        Err(InstallError::FileSystem(AxiomError::AlreadyExists))
    );
    filesystem::check().expect("consistent tree");

    rejected
}

/// The offsets of the image's `PT_LOAD` program headers, in order.
fn load_headers(image: &[u8]) -> impl Iterator<Item = usize> {
    let table = to_usize(read_u64(image, PROGRAM_HEADERS_OFFSET));

    (0..16)
        .map(move |index| table + index * PROGRAM_HEADER_SIZE)
        .filter(move |&at| read_u32(image, at) == PT_LOAD)
}

fn first_load_header(image: &[u8]) -> usize {
    load_headers(image).next().expect("a PT_LOAD header")
}

fn nth_load_vaddr(image: &[u8], n: usize) -> u64 {
    let at = load_headers(image).nth(n).expect("enough PT_LOAD headers");
    read_u64(image, at + 16)
}

fn read_u32(bytes: &[u8], at: usize) -> u32 {
    u32::from_le_bytes(bytes[at..at + 4].try_into().expect("4 bytes"))
}

fn read_u64(bytes: &[u8], at: usize) -> u64 {
    u64::from_le_bytes(bytes[at..at + 8].try_into().expect("8 bytes"))
}

fn write_u32(bytes: &mut [u8], at: usize, value: u32) {
    bytes[at..at + 4].copy_from_slice(&value.to_le_bytes());
}

fn write_u64(bytes: &mut [u8], at: usize, value: u64) {
    bytes[at..at + 8].copy_from_slice(&value.to_le_bytes());
}
