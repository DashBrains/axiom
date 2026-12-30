//! The ABI version note: which versions load, and which notes are refused.

use abi::version::{LEGACY, NOTE_DESCRIPTOR_SIZE, NOTE_NAME_SIZE, NOTE_TYPE};

use super::*;

/// Where the note tests put the first note segment in the file.
const NOTES_OFFSET: u64 = 0x4000;
const GNU_BUILD_ID: u32 = 3;
const GNU_PROPERTY: u32 = 5;

/// The bytes of one note, with every field free to be wrong.
#[derive(Clone)]
struct RawNote {
    name_size: u32,
    descriptor_size: u32,
    kind: u32,
    /// The name and its padding.
    name: Vec<u8>,
    /// The descriptor and its padding.
    descriptor: Vec<u8>,
}

impl RawNote {
    fn abi(program: Version) -> Self {
        let mut descriptor = Vec::new();
        descriptor.extend(program.major.to_le_bytes());
        descriptor.extend(program.minor.to_le_bytes());
        descriptor.extend(0u32.to_le_bytes());
        Self {
            name_size: NOTE_NAME_SIZE,
            descriptor_size: NOTE_DESCRIPTOR_SIZE,
            kind: NOTE_TYPE,
            name: b"Axiom\0\0\0".to_vec(),
            descriptor,
        }
    }

    /// A note as toolchains emit it, padded for a segment with `alignment`.
    fn gnu(kind: u32, size: usize, alignment: usize) -> Self {
        Self {
            name_size: 4,
            descriptor_size: u32::try_from(size).unwrap(),
            kind,
            name: b"GNU\0".to_vec(),
            descriptor: vec![0xa5; size.next_multiple_of(alignment)],
        }
    }

    fn bytes(&self) -> Vec<u8> {
        let mut bytes = Vec::new();
        for field in [self.name_size, self.descriptor_size, self.kind] {
            bytes.extend(field.to_le_bytes());
        }
        bytes.extend(&self.name);
        bytes.extend(&self.descriptor);
        bytes
    }
}

/// One `PT_NOTE` segment.
struct NoteSegment {
    alignment: u64,
    bytes: Vec<u8>,
}

impl NoteSegment {
    fn new(alignment: u64, notes: &[RawNote]) -> Self {
        Self {
            alignment,
            bytes: notes.iter().flat_map(RawNote::bytes).collect(),
        }
    }
}

/// The valid image with these note segments, one page apart at the end of
/// the file. The last one ends the file.
fn image_with(segments: &[NoteSegment]) -> Vec<u8> {
    let mut headers = valid_segments();
    for (index, segment) in segments.iter().enumerate() {
        headers.push(Ph {
            offset: NOTES_OFFSET + to_u64(index) * PAGE_SIZE,
            filesz: to_u64(segment.bytes.len()),
            memsz: to_u64(segment.bytes.len()),
            ..other(PT_NOTE)
        });
    }

    let mut bytes = image(BASE + 0x10, &headers);
    for (index, segment) in segments.iter().enumerate() {
        put64(&mut bytes, note_header(index) + 48, segment.alignment);
        let start = usize::try_from(NOTES_OFFSET).unwrap() + index * 0x1000;
        bytes.resize(start, 0);
        bytes.extend(&segment.bytes);
    }
    bytes
}

/// Where the program header of note segment `index` starts.
fn note_header(index: usize) -> usize {
    HEADER_SIZE + (valid_segments().len() + index) * PROGRAM_HEADER_SIZE
}

/// Loads the valid image with one 4-aligned segment of `notes`.
fn load_with(notes: &[RawNote]) -> Result<Option<Version>, ElfError> {
    validate(&image_with(&[NoteSegment::new(4, notes)]), &POLICY).map(|plan| plan.abi_note)
}

/// What a kernel of version `kernel` makes of a program for `program`.
fn load_on(kernel: Version, program: Version) -> Result<Option<Version>, ElfError> {
    let policy = Policy {
        kernel_abi: kernel,
        ..POLICY
    };
    let bytes = image_with(&[NoteSegment::new(4, &[RawNote::abi(program)])]);
    validate(&bytes, &policy).map(|plan| plan.abi_note)
}

fn abi_note() -> RawNote {
    RawNote::abi(KERNEL_ABI)
}

/// The bytes of the version note of a program for `program`.
pub(super) fn abi_note_bytes(program: Version) -> Vec<u8> {
    RawNote::abi(program).bytes()
}

#[test]
fn the_note_the_abi_crate_defines_is_the_note_this_parser_reads() {
    let note = version::NOTE;
    let expected = RawNote::abi(version::CURRENT);

    let mut bytes = Vec::new();
    for field in [note.name_size, note.descriptor_size, note.kind] {
        bytes.extend(field.to_le_bytes());
    }
    bytes.extend(note.name);
    bytes.extend(note.major.to_le_bytes());
    bytes.extend(note.minor.to_le_bytes());
    bytes.extend(note.flags.to_le_bytes());

    assert_eq!(bytes, expected.bytes());
    assert_eq!(bytes.len(), size_of::<version::Note>());
}

#[test]
fn a_program_without_a_note_counts_as_1_0() {
    assert_eq!(validate(&valid_image(), &POLICY).unwrap().abi_note, None);

    let policy = Policy {
        kernel_abi: Version::new(2, 0),
        ..POLICY
    };
    assert_eq!(
        validate(&valid_image(), &policy),
        Err(ElfError::AbiMismatch {
            program: LEGACY,
            kernel: Version::new(2, 0)
        })
    );
}

#[test]
fn only_served_versions_load() {
    let version = Version::new;
    let served = [
        (version(1, 3), version(1, 0)),
        (version(1, 3), version(1, 3)),
        (version(2, 0), version(2, 0)),
        (version(2, 4), version(2, 0)),
        (version(2, 4), version(2, 4)),
    ];
    for (kernel, program) in served {
        assert_eq!(
            load_on(kernel, program),
            Ok(Some(program)),
            "{program} on {kernel}"
        );
    }

    let refused = [
        (version(1, 3), version(1, 1)),
        (version(1, 3), version(1, 2)),
        (version(1, 3), version(1, 4)),
        (version(1, 3), version(2, 0)),
        (version(1, 3), version(0, 3)),
        (version(2, 4), version(1, 0)),
        (version(2, 4), version(1, 4)),
        (version(2, 4), version(2, 5)),
        (version(2, 4), version(3, 0)),
    ];
    for (kernel, program) in refused {
        assert_eq!(
            load_on(kernel, program),
            Err(ElfError::AbiMismatch { program, kernel }),
            "{program} on {kernel}"
        );
    }
}

#[test]
fn the_version_decides_before_the_segments() {
    let mut bytes = image_with(&[NoteSegment::new(4, &[RawNote::abi(Version::new(2, 0))])]);
    put32(&mut bytes, HEADER_SIZE, PT_TLS);

    assert_eq!(
        validate(&bytes, &POLICY),
        Err(ElfError::AbiMismatch {
            program: Version::new(2, 0),
            kernel: KERNEL_ABI
        })
    );
}

#[test]
fn every_truncation_of_the_segment_is_refused() {
    let whole = NoteSegment::new(4, &[abi_note()]);
    for length in 1..whole.bytes.len() {
        let segment = NoteSegment {
            alignment: 4,
            bytes: whole.bytes[..length].to_vec(),
        };
        assert_eq!(
            validate(&image_with(&[segment]), &POLICY),
            Err(ElfError::NoteOutOfBounds),
            "{length} bytes"
        );
    }

    let empty = NoteSegment::new(4, &[]);
    assert_eq!(
        validate(&image_with(&[empty]), &POLICY).unwrap().abi_note,
        None,
        "an empty segment holds no note"
    );
}

#[test]
fn every_truncation_of_the_file_is_refused() {
    let whole = image_with(&[NoteSegment::new(4, &[abi_note()])]);
    for missing in 1..=abi_note().bytes().len() {
        assert_eq!(
            validate(&whole[..whole.len() - missing], &POLICY),
            Err(ElfError::NoteOutOfBounds),
            "{missing} bytes short"
        );
    }
}

#[test]
fn a_segment_outside_the_file_is_refused() {
    for (field, value) in [
        (8, u64::MAX),
        (8, u64::MAX - 27),
        (8, NOTES_OFFSET + 1),
        (32, u64::MAX),
        (32, 29),
    ] {
        let mut bytes = image_with(&[NoteSegment::new(4, &[abi_note()])]);
        put64(&mut bytes, note_header(0) + field, value);
        assert_eq!(
            validate(&bytes, &POLICY),
            Err(ElfError::NoteOutOfBounds),
            "field {field} = {value:#x}"
        );
    }
}

#[test]
fn a_wrong_value_in_any_fixed_field_is_refused() {
    let mut kind = abi_note();
    kind.kind = 2;
    let mut flags = abi_note();
    flags.descriptor[4] = 1;
    let mut last_flag = abi_note();
    last_flag.descriptor[7] = 0x80;
    let mut no_zero_byte = abi_note();
    no_zero_byte.name_size = 5;
    let mut padding_in_name = abi_note();
    padding_in_name.name_size = 8;
    let mut longer_name = abi_note();
    longer_name.name = b"Axiomatic\0\0\0".to_vec();
    longer_name.name_size = 10;
    let mut wrong_last_byte = abi_note();
    wrong_last_byte.name = b"Axioms\0\0".to_vec();
    let mut dirty_padding = abi_note();
    dirty_padding.name[7] = 1;
    let mut short_descriptor = abi_note();
    short_descriptor.descriptor_size = 4;
    short_descriptor.descriptor.truncate(4);
    let mut empty_descriptor = abi_note();
    empty_descriptor.descriptor_size = 0;
    empty_descriptor.descriptor.clear();
    let mut long_descriptor = abi_note();
    long_descriptor.descriptor_size = 12;
    long_descriptor.descriptor.extend([0; 4]);

    let cases = [
        ("type", kind),
        ("flags", flags),
        ("last flag", last_flag),
        ("name without its zero byte", no_zero_byte),
        ("name size with padding", padding_in_name),
        ("longer name", longer_name),
        ("other sixth byte", wrong_last_byte),
        ("padding", dirty_padding),
        ("short descriptor", short_descriptor),
        ("empty descriptor", empty_descriptor),
        ("long descriptor", long_descriptor),
    ];
    for (field, note) in cases {
        assert_eq!(load_with(&[note]), Err(ElfError::BadAbiNote), "{field}");
    }
}

#[test]
fn sizes_that_overflow_are_refused() {
    let mut name = abi_note();
    name.name_size = u32::MAX;
    let mut descriptor = abi_note();
    descriptor.descriptor_size = u32::MAX;

    for note in [name, descriptor] {
        assert_eq!(load_with(&[note]), Err(ElfError::NoteOutOfBounds));
    }
}

#[test]
fn a_note_with_another_name_is_ignored() {
    let mut lower_case = abi_note();
    lower_case.name = b"axiom\0\0\0".to_vec();
    let mut prefix = abi_note();
    prefix.name = b"Axio\0\0\0\0".to_vec();
    let mut nameless = abi_note();
    nameless.name_size = 0;
    nameless.name.clear();

    for note in [lower_case, prefix, nameless] {
        assert_eq!(load_with(&[note]), Ok(None));
    }
}

#[test]
fn two_abi_notes_are_refused_wherever_they_lie() {
    assert_eq!(
        load_with(&[abi_note(), abi_note()]),
        Err(ElfError::DuplicateAbiNote)
    );

    let segments = [
        NoteSegment::new(4, &[abi_note()]),
        NoteSegment::new(4, &[RawNote::abi(LEGACY)]),
    ];
    assert_eq!(
        validate(&image_with(&segments), &POLICY),
        Err(ElfError::DuplicateAbiNote)
    );
}

#[test]
fn an_abi_note_in_a_segment_aligned_to_eight_is_refused() {
    let mut note = abi_note();
    note.name.extend([0; 4]);

    assert_eq!(
        validate(&image_with(&[NoteSegment::new(8, &[note])]), &POLICY),
        Err(ElfError::BadAbiNote)
    );
}

#[test]
fn segment_alignment_decides_the_padding() {
    for alignment in [0, 1, 4] {
        let segment = NoteSegment::new(alignment, &[abi_note()]);
        let plan = validate(&image_with(&[segment]), &POLICY).unwrap();
        assert_eq!(plan.abi_note, Some(KERNEL_ABI), "alignment {alignment}");
    }
    for alignment in [2, 3, 5, 16, 0x1000, u64::MAX] {
        let segment = NoteSegment::new(alignment, &[abi_note()]);
        assert_eq!(
            validate(&image_with(&[segment]), &POLICY),
            Err(ElfError::BadNoteAlignment),
            "alignment {alignment}"
        );
    }
}

#[test]
fn toolchain_notes_beside_the_abi_note_are_ignored() {
    // A build ID with a size that needs padding, before and after the note.
    let build_id = RawNote::gnu(GNU_BUILD_ID, 18, 4);
    assert_eq!(
        load_with(&[build_id.clone(), abi_note(), build_id.clone()]),
        Ok(Some(KERNEL_ABI))
    );

    // Property notes in their own segment, padded to eight bytes.
    let properties = [
        RawNote::gnu(GNU_PROPERTY, 12, 8),
        RawNote::gnu(GNU_PROPERTY, 16, 8),
    ];
    let segments = [
        NoteSegment::new(8, &properties),
        NoteSegment::new(4, &[build_id, abi_note()]),
    ];
    let plan = validate(&image_with(&segments), &POLICY).unwrap();
    assert_eq!(plan.abi_note, Some(KERNEL_ABI));
}

#[test]
fn padding_after_the_last_descriptor_can_be_missing() {
    let mut build_id = RawNote::gnu(GNU_BUILD_ID, 18, 4);
    build_id.descriptor.truncate(18);

    assert_eq!(load_with(&[abi_note(), build_id]), Ok(Some(KERNEL_ABI)));
}

#[test]
fn a_damaged_ignored_note_is_refused() {
    let mut damaged = RawNote::gnu(GNU_BUILD_ID, 20, 4);
    damaged.descriptor_size = 21;

    assert_eq!(
        load_with(&[abi_note(), damaged]),
        Err(ElfError::NoteOutOfBounds)
    );
}

#[test]
fn a_mismatch_names_both_versions() {
    let error = load_on(Version::new(1, 3), Version::new(1, 2)).unwrap_err();

    assert_eq!(
        error.to_string(),
        "built for kernel ABI 1.2, this kernel has 1.3"
    );
}
