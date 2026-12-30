//! The thread-local segment: each row of the table in ADR 0059.

use super::notes::abi_note_bytes;
use super::*;

const NOTE_OFFSET: u64 = 0x5000;
/// The largest block of variables: as many bytes as a whole program.
const LARGEST: u64 = POLICY.max_pages * PAGE_SIZE;

/// A `PT_TLS` header with its alignment.
#[derive(Clone, Copy)]
struct ThreadLocal {
    header: Ph,
    align: u64,
}

/// 0x18 bytes of template inside the file part of the valid image's data
/// segment, and 0x28 zeros.
fn valid() -> ThreadLocal {
    ThreadLocal {
        header: Ph {
            kind: PT_TLS,
            flags: R,
            offset: 0x3010,
            vaddr: BASE + 0x2010,
            filesz: 0x18,
            memsz: 0x40,
        },
        align: 16,
    }
}

impl ThreadLocal {
    fn at(self, offset: u64, vaddr: u64) -> Self {
        let header = Ph {
            offset,
            vaddr,
            ..self.header
        };
        Self { header, ..self }
    }

    fn sized(self, filesz: u64, memsz: u64) -> Self {
        Self {
            header: self.header.sized(filesz, memsz),
            ..self
        }
    }

    fn flags(self, flags: u32) -> Self {
        let header = Ph {
            flags,
            ..self.header
        };
        Self { header, ..self }
    }

    fn aligned(self, align: u64) -> Self {
        Self { align, ..self }
    }
}

/// An image with these loadable and thread-local segments, whose note names
/// `program`.
fn image_for(program: Version, loads: &[Ph], thread_locals: &[ThreadLocal]) -> Vec<u8> {
    let note = abi_note_bytes(program);
    let mut headers = loads.to_vec();
    headers.extend(thread_locals.iter().map(|segment| segment.header));
    headers.push(Ph {
        offset: NOTE_OFFSET,
        filesz: to_u64(note.len()),
        memsz: to_u64(note.len()),
        ..other(PT_NOTE)
    });

    let mut bytes = image(BASE + 0x10, &headers);
    let align_of = |header: usize| HEADER_SIZE + header * PROGRAM_HEADER_SIZE + 48;
    for (index, segment) in thread_locals.iter().enumerate() {
        put64(&mut bytes, align_of(loads.len() + index), segment.align);
    }
    put64(&mut bytes, align_of(headers.len() - 1), 4);
    bytes.resize(usize::try_from(NOTE_OFFSET).unwrap(), 0);
    bytes.extend(note);
    bytes
}

/// Loads the valid image with these thread-local segments.
fn load_all(thread_locals: &[ThreadLocal]) -> Result<LoadPlan, ElfError> {
    let bytes = image_for(KERNEL_ABI, &valid_segments(), thread_locals);
    validate(&bytes, &POLICY)
}

/// Why the valid image with this thread-local segment is refused, if it is.
fn refusal(segment: ThreadLocal) -> Option<ElfError> {
    load_all(&[segment]).err()
}

#[test]
fn one_segment_is_accepted_and_maps_nothing() {
    assert_eq!(load_all(&[valid()]), load_all(&[]));
    assert_eq!(load_all(&[valid()]).unwrap().segments().count(), 3);
}

#[test]
fn a_segment_before_the_loadable_ones_is_accepted() {
    let mut bytes = image_for(KERNEL_ABI, &valid_segments(), &[valid()]);
    let (first, thread_local) = (HEADER_SIZE, HEADER_SIZE + 3 * PROGRAM_HEADER_SIZE);
    for offset in 0..PROGRAM_HEADER_SIZE {
        bytes.swap(first + offset, thread_local + offset);
    }
    assert_eq!(
        validate(&bytes, &POLICY).unwrap().segments().count(),
        3,
        "the template is looked for in every segment"
    );
}

#[test]
fn a_second_segment_is_refused() {
    let empty = valid().sized(0, 0);
    for second in [valid(), empty] {
        assert_eq!(
            load_all(&[valid(), second]),
            Err(ElfError::DuplicateThreadLocal)
        );
    }
}

#[test]
fn a_program_that_cannot_set_the_pointer_is_refused() {
    let refused = Err(ElfError::UnsupportedSegment(PT_TLS));
    let old = image_for(version::LEGACY, &valid_segments(), &[valid()]);
    assert_eq!(validate(&old, &POLICY), refused);

    let mut headers = valid_segments();
    headers.push(valid().header);
    assert_eq!(with_segments(headers), refused, "without a note");
}

#[test]
fn another_version_wins_over_every_fault_of_the_segment() {
    let program = Version::new(1, 9);
    let mismatch = Err(ElfError::AbiMismatch {
        program,
        kernel: KERNEL_ABI,
    });
    let faults = [
        vec![valid(), valid()],
        vec![valid().aligned(3)],
        vec![valid().sized(0x41, 0x40)],
        vec![valid().flags(RX)],
        vec![valid().at(u64::MAX, BASE)],
    ];
    for segments in faults {
        let bytes = image_for(program, &valid_segments(), &segments);
        assert_eq!(validate(&bytes, &POLICY), mismatch);
    }
}

#[test]
fn alignments_are_0_1_and_powers_of_two_up_to_a_page() {
    for align in [0, 1, 2, 4, 8, 16] {
        assert_eq!(refusal(valid().aligned(align)), None, "{align}");
    }
    // The template at the start of the data segment, so that every power of
    // two up to a page divides the distance.
    let at_page = valid().at(0x3000, BASE + 0x2000);
    for align in [64, 2048, PAGE_SIZE] {
        assert_eq!(refusal(at_page.aligned(align)), None, "{align}");
    }
    for align in [3, 12, 24, 4095, 4097, 2 * PAGE_SIZE, 1 << 63, u64::MAX] {
        assert_eq!(
            refusal(at_page.aligned(align)),
            Some(ElfError::BadThreadLocalAlignment),
            "{align}"
        );
    }
}

#[test]
fn sizes_are_limited() {
    assert_eq!(refusal(valid().sized(0x18, 0x18)), None, "no zeros");
    assert_eq!(
        refusal(valid().sized(0x18, 0x17)),
        Some(ElfError::FileSizeExceedsMemorySize)
    );
    assert_eq!(refusal(valid().sized(0x18, LARGEST)), None);
    for size in [LARGEST + 1, u64::MAX] {
        assert_eq!(
            refusal(valid().sized(0x18, size)),
            Some(ElfError::TooLarge),
            "{size:#x}"
        );
    }
}

#[test]
fn sizes_of_0_are_valid() {
    assert_eq!(refusal(valid().sized(0, 0x40)), None, "zeros only");
    assert_eq!(refusal(valid().sized(0, 0)), None, "nothing");

    // Without bytes in the file, the offset means nothing.
    for offset in [0, 1, u64::MAX] {
        let zeros = valid().at(offset, BASE + 0x9000).sized(0, 0x40);
        assert_eq!(refusal(zeros), None, "{offset:#x}");
    }
}

#[test]
fn the_address_range_stays_in_the_window() {
    let zeros = valid().sized(0, 0x40);
    assert_eq!(refusal(zeros.at(0, WINDOW_START)), None);
    assert_eq!(refusal(zeros.at(0, WINDOW_END - 0x40)), None);
    for vaddr in [0, WINDOW_START - 16, WINDOW_END - 0x3f, WINDOW_END] {
        assert_eq!(
            refusal(zeros.at(0, vaddr)),
            Some(ElfError::OutsideWindow),
            "{vaddr:#x}"
        );
    }
    assert_eq!(
        refusal(zeros.at(0, u64::MAX - 0x3f)),
        Some(ElfError::AddressOverflow)
    );
}

#[test]
fn flags_allow_reading_and_no_execution() {
    assert_eq!(refusal(valid().flags(RW)), None);
    for flags in [0, PF_W, PF_X, RX, PF_W | PF_X, RW | PF_X] {
        assert_eq!(
            refusal(valid().flags(flags)),
            Some(ElfError::BadThreadLocalFlags),
            "{flags:#x}"
        );
    }
}

#[test]
fn the_template_lies_in_the_file() {
    let file_end = NOTE_OFFSET + to_u64(abi_note_bytes(KERNEL_ABI).len());
    let unaligned = valid().aligned(1);
    for offset in [file_end - 0x17, file_end, 1 << 40] {
        assert_eq!(
            refusal(unaligned.at(offset, BASE + 0x2010)),
            Some(ElfError::FileRangeOutOfBounds),
            "{offset:#x}"
        );
    }
    assert_eq!(
        refusal(unaligned.at(u64::MAX - 0x10, BASE + 0x2010)),
        Some(ElfError::AddressOverflow)
    );
}

#[test]
fn the_template_lies_in_the_file_part_of_one_segment() {
    let unaligned = valid().aligned(1);
    let (first, last) = (0x3000, 0x3000 + 0x30 - 0x18);
    for offset in [first, last] {
        let inside = unaligned.at(offset, BASE + offset - 0x1000);
        assert_eq!(refusal(inside), None, "{offset:#x}");
    }
    // The last one reaches from the file bytes into the zeros of the segment.
    for offset in [first - 1, first - 0x18, last + 1] {
        let outside = unaligned.at(offset, BASE + offset - 0x1000);
        assert_eq!(
            refusal(outside),
            Some(ElfError::ThreadLocalNotLoaded),
            "{offset:#x}"
        );
    }

    // Two neighbors hold one half each.
    let loads = [
        load(RX, 0x1000, BASE).sized(0x100, 0x100),
        load(R, 0x2000, BASE + 0x1000).sized(0x1000, 0x1000),
        load(RW, 0x3000, BASE + 0x2000).sized(0x1000, 0x1000),
    ];
    let across = unaligned.at(0x3000 - 8, BASE + 0x2000 - 8);
    assert_eq!(
        validate(&image_for(KERNEL_ABI, &loads, &[across]), &POLICY),
        Err(ElfError::ThreadLocalNotLoaded)
    );
}

#[test]
fn the_template_lies_at_the_address_where_its_bytes_are_loaded() {
    for vaddr in [BASE + 0x2000, BASE + 0x2020, BASE + 0x1010, WINDOW_START] {
        assert_eq!(
            refusal(valid().at(0x3010, vaddr)),
            Some(ElfError::ThreadLocalNotLoaded),
            "{vaddr:#x}"
        );
    }
}

#[test]
fn offset_and_address_agree_modulo_the_alignment() {
    assert_eq!(
        refusal(valid().at(0x3010, BASE + 0x2018)),
        Some(ElfError::Misaligned)
    );
    // An address that is no multiple is fine if the offset is off by the same.
    let shifted = valid().at(0x3008, BASE + 0x2008).aligned(PAGE_SIZE);
    assert_eq!(refusal(shifted), None);
}

#[test]
fn the_segment_with_the_template_is_readable() {
    let mut loads = valid_segments();
    loads[2].flags = PF_W;
    assert_eq!(
        validate(&image_for(KERNEL_ABI, &loads, &[valid()]), &POLICY),
        Err(ElfError::ThreadLocalNotLoaded)
    );

    // Another segment with the same bytes can hold it.
    loads.push(load(R, 0x3000, BASE + 0x8000).sized(0x30, 0x30));
    let other = valid().at(0x3010, BASE + 0x8010);
    let bytes = image_for(KERNEL_ABI, &loads, &[other]);
    assert!(validate(&bytes, &POLICY).is_ok());
}

#[test]
fn a_fault_of_a_loadable_segment_comes_first() {
    let mut loads = valid_segments();
    loads[1].flags = RW | PF_X;
    let bytes = image_for(KERNEL_ABI, &loads, &[valid().flags(0)]);
    assert_eq!(
        validate(&bytes, &POLICY),
        Err(ElfError::WritableAndExecutable)
    );
}
