//! Pure plans and boundary refusals, without syscalls.

extern crate std;

use std::vec;
use std::vec::Vec;

use abi::memory::Permissions;
use abi::process::{HANDLE_SLOTS, MAX_PROGRAM_PAGES, STACK_REGION, STACK_TOP};
use abi::start::{self, Role, USER_ROLE_BASE};
use abi::user;

use crate::layout::{RecordPlacement, start_layout};

use super::*;

const ELF_HEADER: usize = 64;
const PROGRAM_HEADER: usize = 56;
const LOAD: usize = ELF_HEADER;
const NOTE: usize = LOAD + 2 * PROGRAM_HEADER;
const NOTE_DATA: usize = 512;
const CODE: u64 = user::WINDOW_START + 0x20_0000;
const DATA: u64 = CODE + 2 * user::PAGE_SIZE;

fn put(bytes: &mut [u8], offset: usize, value: &[u8]) {
    bytes[offset..offset + value.len()].copy_from_slice(value);
}

fn fixture() -> Vec<u8> {
    let mut image = vec![0; 0x2003];
    put(&mut image, 0, b"\x7fELF\x02\x01\x01");
    put(&mut image, 16, &[2, 0, 62, 0, 1, 0, 0, 0]);
    put(&mut image, 24, &(CODE + 3).to_le_bytes());
    put(&mut image, 32, &(ELF_HEADER as u64).to_le_bytes());
    put(&mut image, 52, &[64, 0, 56, 0, 3, 0]);

    for (header, flags, offset, address) in [
        (LOAD, 5u32, 0x1003u64, CODE + 3),
        (LOAD + PROGRAM_HEADER, 6, 0x2000, DATA),
    ] {
        put(&mut image, header, &1u32.to_le_bytes());
        put(&mut image, header + 4, &flags.to_le_bytes());
        put(&mut image, header + 8, &offset.to_le_bytes());
        put(&mut image, header + 16, &address.to_le_bytes());
        put(&mut image, header + 32, &3u64.to_le_bytes());
        put(
            &mut image,
            header + 40,
            &(user::PAGE_SIZE - 3).to_le_bytes(),
        );
        put(&mut image, header + 48, &user::PAGE_SIZE.to_le_bytes());
        put(
            &mut image,
            usize::try_from(offset).unwrap(),
            &[0xab, 0xcd, 0xef],
        );
    }
    put(&mut image, NOTE, &4u32.to_le_bytes());
    put(&mut image, NOTE + 8, &(NOTE_DATA as u64).to_le_bytes());
    put(&mut image, NOTE + 32, &28u64.to_le_bytes());
    put(&mut image, NOTE + 48, &4u64.to_le_bytes());
    put(&mut image, NOTE_DATA, &[6, 0, 0, 0, 8, 0, 0, 0, 1, 0, 0, 0]);
    put(&mut image, NOTE_DATA + 12, &version::NOTE_NAME);
    put(
        &mut image,
        NOTE_DATA + 20,
        &version::CURRENT.major.to_le_bytes(),
    );
    put(
        &mut image,
        NOTE_DATA + 22,
        &version::CURRENT.minor.to_le_bytes(),
    );
    image
}

#[test]
fn plan_matches_the_kernel_policy_and_preserves_partial_pages() {
    let bytes = fixture();
    let image = Image::new(&bytes).unwrap();
    let kernel = elf_check::validate(&bytes, &elf_check::program_policy()).unwrap();
    assert_eq!(image.plan, kernel);
    assert_eq!(image.version, version::CURRENT);
    assert_eq!(image.plan.entry, CODE + 3);
    let maps: Vec<_> = image
        .plan
        .segments()
        .map(|segment| {
            let (start, end) = segment.pages();
            let contents = segment.file_bytes(image.bytes).unwrap();
            (
                start,
                end,
                segment.vaddr - start,
                contents,
                segment.permissions.mapping(),
            )
        })
        .collect();
    assert_eq!(
        maps,
        [
            (
                CODE,
                CODE + user::PAGE_SIZE,
                3,
                &[0xab, 0xcd, 0xef][..],
                Permissions::READ_EXECUTE
            ),
            (
                DATA,
                DATA + user::PAGE_SIZE,
                0,
                &[0xab, 0xcd, 0xef][..],
                Permissions::READ_WRITE
            ),
        ]
    );
}

#[test]
fn malformed_inputs_and_error_order() {
    let overlap = CODE.to_le_bytes();
    let guard = STACK_REGION.0.to_le_bytes();
    let outside = user::WINDOW_END.to_le_bytes();
    let over_budget = (MAX_PROGRAM_PAGES * user::PAGE_SIZE).to_le_bytes();
    let bad_version = (version::CURRENT.minor + 1).to_le_bytes();
    let cases: &[(usize, &[u8], ElfError)] = &[
        (0, b"?", ElfError::BadMagic),
        (4, &[1], ElfError::BadClass),
        (5, &[2], ElfError::BadEndianness),
        (6, &[2], ElfError::BadVersion),
        (16, &[3], ElfError::NotExecutable),
        (18, &[3], ElfError::WrongMachine),
        (54, &[57], ElfError::BadProgramHeaderSize),
        (56, &[0], ElfError::BadProgramHeaderCount),
        (
            32,
            &u64::MAX.to_le_bytes(),
            ElfError::ProgramHeadersOutOfBounds,
        ),
        (LOAD, &[3], ElfError::UnsupportedSegment(3)),
        (LOAD + 40, &[0; 8], ElfError::EmptySegment),
        (
            LOAD + 32,
            &user::PAGE_SIZE.to_le_bytes(),
            ElfError::FileSizeExceedsMemorySize,
        ),
        (
            LOAD + 8,
            &0x9003u64.to_le_bytes(),
            ElfError::FileRangeOutOfBounds,
        ),
        (LOAD + 8, &0x1000u64.to_le_bytes(), ElfError::Misaligned),
        (LOAD + 4, &[7], ElfError::WritableAndExecutable),
        (
            LOAD + PROGRAM_HEADER + 16,
            &outside,
            ElfError::OutsideWindow,
        ),
        (
            LOAD + PROGRAM_HEADER + 16,
            &guard,
            ElfError::OverlapsReserved,
        ),
        (LOAD + PROGRAM_HEADER + 16, &overlap, ElfError::Overlapping),
        (LOAD + PROGRAM_HEADER + 40, &over_budget, ElfError::TooLarge),
        (24, &DATA.to_le_bytes(), ElfError::EntryNotExecutable),
        (NOTE + 48, &[2], ElfError::BadNoteAlignment),
        (NOTE + 8, &u64::MAX.to_le_bytes(), ElfError::NoteOutOfBounds),
        (NOTE_DATA + 24, &[1], ElfError::BadAbiNote),
        (
            NOTE_DATA + 22,
            &bad_version,
            ElfError::AbiMismatch {
                program: Version::new(version::CURRENT.major, u16::from_le_bytes(bad_version)),
                kernel: version::CURRENT,
            },
        ),
    ];
    for &(offset, value, expected) in cases {
        let mut bytes = fixture();
        put(&mut bytes, offset, value);
        assert_eq!(
            Image::new(&bytes).err(),
            Some(Error::Image(expected)),
            "{offset}"
        );
    }
    let mut bytes = fixture();
    put(&mut bytes, LOAD + 4, &[7]);
    put(&mut bytes, NOTE_DATA + 24, &[1]);
    assert_eq!(
        Image::new(&bytes).err(),
        Some(Error::Image(ElfError::BadAbiNote))
    );
    bytes.resize(usize::try_from(MAX_PROGRAM_BYTES).unwrap() + 1, 0);
    assert_eq!(
        Image::new(&bytes).err(),
        Some(Error::Image(ElfError::TooLarge))
    );

    let mut bytes = fixture();
    put(&mut bytes, NOTE, &[0]);
    assert_eq!(Image::new(&bytes).err(), Some(Error::LegacyImage));
    assert_eq!(
        Image::new(&[]).err(),
        Some(Error::Image(ElfError::TruncatedHeader))
    );
}

#[test]
fn start_sizes_and_validation_order() {
    let no_roles = || core::iter::empty();
    assert_eq!(
        start_layout(no_roles(), &[]).unwrap().stack(),
        STACK_TOP - 16
    );
    assert_eq!(
        start_layout(no_roles(), &[b""]).unwrap().stack(),
        STACK_TOP - 48,
    );
    let spawn_roles = || (0..4).map(|place| (Role::GRANT, place));
    assert_eq!(
        start_layout(spawn_roles(), &[&[0; 256]]),
        Ok(RecordPlacement::Stack {
            pointer: STACK_TOP - 384
        }),
    );
    assert_eq!(
        start_layout(spawn_roles(), &[&[0; 257]]),
        Ok(RecordPlacement::Separate {
            size: user::PAGE_SIZE
        }),
    );
    let large = vec![0; start::MAX_LENGTH - 37];
    assert_eq!(
        start_layout(no_roles(), &[&large]),
        Ok(RecordPlacement::Separate {
            size: start::MAX_LENGTH as u64
        }),
    );
    assert_eq!(
        start_layout([(Role::CONTROL, 1)].into_iter(), &[&large]),
        Err(Error::Record(StartError::LengthTooLarge)),
    );
    assert_eq!(
        start_layout([(Role::CONTROL, 1)].into_iter(), &[]),
        Err(Error::Record(StartError::InvalidRoleArgument)),
    );
    assert_eq!(
        start_layout([(Role::GRANT, 3); 2].into_iter(), &[]),
        Err(Error::Record(StartError::DuplicateRole)),
    );
    assert_eq!(
        start_layout(
            [(Role::from_raw(USER_ROLE_BASE), 7); HANDLE_SLOTS + 1].into_iter(),
            &[]
        ),
        Err(Error::Kernel(AxiomError::OutOfMemory)),
    );
}
