//! `test-elf-malformed`: corrupted copies of the real `user-hello` image are
//! rejected by the loader before anything is mapped, and the kernel keeps
//! running the valid image afterwards.

use alloc::vec::Vec;

use elf_check::ElfError;

use crate::arch::ring3::UserReturn;
use crate::console::println;
use crate::loader::{self, LoadError};
use crate::memory;

const PROGRAM_HEADERS_OFFSET: usize = 32;
const PROGRAM_HEADER_SIZE: usize = 56;
const PT_LOAD: u32 = 1;

pub fn run() {
    let image = loader::ramdisk().expect("boot ramdisk");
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
        &|bytes| write_u64(bytes, first_load + 16, 0xffff_8000_0001_0000),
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

    // The valid image still loads and runs.
    assert_eq!(loader::run_ramdisk_program(), Ok(UserReturn::Exited(42)));
    println!("test elf-malformed: {rejected} malformed images rejected, valid image still runs");
}

fn first_load_header(image: &[u8]) -> usize {
    let table = read_u64(image, PROGRAM_HEADERS_OFFSET) as usize;
    (0..16)
        .map(|index| table + index * PROGRAM_HEADER_SIZE)
        .find(|&at| read_u32(image, at) == PT_LOAD)
        .expect("a PT_LOAD header")
}

fn nth_load_vaddr(image: &[u8], n: usize) -> u64 {
    let table = read_u64(image, PROGRAM_HEADERS_OFFSET) as usize;
    let at = (0..16)
        .map(|index| table + index * PROGRAM_HEADER_SIZE)
        .filter(|&at| read_u32(image, at) == PT_LOAD)
        .nth(n)
        .expect("enough PT_LOAD headers");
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
