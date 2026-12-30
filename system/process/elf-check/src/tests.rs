use super::*;

mod notes;
mod thread_local;

const WINDOW_START: u64 = 0x0000_0080_0000_0000;
const WINDOW_END: u64 = 0x0000_0080_4000_0000;
const BASE: u64 = WINDOW_START + 0x1000_0000;
/// A stack at 8 MiB into the window with one guard page below 4 pages.
const RESERVED: [(u64, u64); 1] = [(WINDOW_START + 0x7F_B000, WINDOW_START + 0x80_0000)];
const POLICY: Policy<'static> = Policy {
    kernel_abi: KERNEL_ABI,
    window_start: WINDOW_START,
    window_end: WINDOW_END,
    reserved: &RESERVED,
    max_pages: 64,
};

/// The kernel version these tests load for.
const KERNEL_ABI: Version = Version::new(1, 3);

const PT_NULL: u32 = 0;

const RX: u32 = PF_R | PF_X;
const R: u32 = PF_R;
const RW: u32 = PF_R | PF_W;

#[derive(Clone, Copy)]
struct Ph {
    kind: u32,
    flags: u32,
    offset: u64,
    vaddr: u64,
    filesz: u64,
    memsz: u64,
}

/// A `PT_LOAD` header of 0x40 file bytes and 0x40 memory bytes.
fn load(flags: u32, offset: u64, vaddr: u64) -> Ph {
    Ph {
        kind: PT_LOAD,
        flags,
        offset,
        vaddr,
        filesz: 0x40,
        memsz: 0x40,
    }
}

impl Ph {
    fn sized(self, filesz: u64, memsz: u64) -> Self {
        Self {
            filesz,
            memsz,
            ..self
        }
    }
}

fn other(kind: u32) -> Ph {
    Ph {
        kind,
        flags: R,
        offset: 0,
        vaddr: 0,
        filesz: 0,
        memsz: 0,
    }
}

/// Text (RX), rodata (R), and data + BSS (RW), each on its own pages.
fn valid_segments() -> Vec<Ph> {
    vec![
        load(RX, 0x1000, BASE).sized(0x100, 0x100),
        load(R, 0x2000, BASE + 0x1000),
        load(RW, 0x3000, BASE + 0x2000).sized(0x30, 0x2000),
    ]
}

/// Builds an ELF64 image: header, program headers at offset 64, and a file
/// long enough for every segment's file bytes.
fn image(entry: u64, headers: &[Ph]) -> Vec<u8> {
    let file_len = headers
        .iter()
        .filter(|ph| ph.kind == PT_LOAD)
        .map(|ph| ph.offset.saturating_add(ph.filesz))
        .filter(|&end| end < 0x10_0000)
        .max()
        .unwrap_or(0)
        .max(to_u64(HEADER_SIZE + headers.len() * PROGRAM_HEADER_SIZE));
    let mut bytes = vec![0u8; usize::try_from(file_len).unwrap()];
    bytes[..4].copy_from_slice(&MAGIC);
    bytes[4] = CLASS_64;
    bytes[5] = DATA_LITTLE_ENDIAN;
    bytes[6] = VERSION_CURRENT;
    put16(&mut bytes, 16, TYPE_EXECUTABLE);
    put16(&mut bytes, 18, MACHINE_X86_64);
    put32(&mut bytes, 20, 1);
    put64(&mut bytes, 24, entry);
    put64(&mut bytes, 32, to_u64(HEADER_SIZE));
    put16(&mut bytes, 52, to_u16(HEADER_SIZE));
    put16(&mut bytes, 54, to_u16(PROGRAM_HEADER_SIZE));
    put16(&mut bytes, 56, to_u16(headers.len()));
    for (index, ph) in headers.iter().enumerate() {
        let at = HEADER_SIZE + index * PROGRAM_HEADER_SIZE;
        put32(&mut bytes, at, ph.kind);
        put32(&mut bytes, at + 4, ph.flags);
        put64(&mut bytes, at + 8, ph.offset);
        put64(&mut bytes, at + 16, ph.vaddr);
        put64(&mut bytes, at + 24, ph.vaddr);
        put64(&mut bytes, at + 32, ph.filesz);
        put64(&mut bytes, at + 40, ph.memsz);
        put64(&mut bytes, at + 48, PAGE_SIZE);
    }
    bytes
}

fn to_u16(value: usize) -> u16 {
    u16::try_from(value).unwrap()
}

fn to_u64(value: usize) -> u64 {
    u64::try_from(value).unwrap()
}

fn valid_image() -> Vec<u8> {
    image(BASE + 0x10, &valid_segments())
}

fn put16(bytes: &mut [u8], at: usize, value: u16) {
    bytes[at..at + 2].copy_from_slice(&value.to_le_bytes());
}

fn put32(bytes: &mut [u8], at: usize, value: u32) {
    bytes[at..at + 4].copy_from_slice(&value.to_le_bytes());
}

fn put64(bytes: &mut [u8], at: usize, value: u64) {
    bytes[at..at + 8].copy_from_slice(&value.to_le_bytes());
}

fn with_segments(segments: Vec<Ph>) -> Result<LoadPlan, ElfError> {
    validate(&image(BASE + 0x10, &segments), &POLICY)
}

fn replace(index: usize, ph: Ph) -> Result<LoadPlan, ElfError> {
    let mut segments = valid_segments();
    segments[index] = ph;
    with_segments(segments)
}

#[test]
fn valid_image_yields_a_load_plan() {
    let plan = validate(&valid_image(), &POLICY).unwrap();
    assert_eq!(plan.entry, BASE + 0x10);
    let segments: Vec<_> = plan.segments().copied().collect();
    assert_eq!(segments.len(), 3);
    assert_eq!(segments[0].permissions, Permissions::ReadExecute);
    assert_eq!(segments[1].permissions, Permissions::Read);
    assert_eq!(segments[2].permissions, Permissions::ReadWrite);
    assert_eq!(
        segments[2].pages(),
        (BASE + 0x2000, BASE + 0x4000),
        "BSS spans two pages"
    );
}

#[test]
fn non_load_headers_are_ignored() {
    let mut segments = valid_segments();
    segments.push(other(PT_NULL));
    segments.push(other(0x6474_e551)); // PT_GNU_STACK
    segments.push(other(0x6474_e552)); // PT_GNU_RELRO
    assert_eq!(with_segments(segments).unwrap().segments().count(), 3);
}

#[test]
fn segment_may_end_exactly_at_the_window_end() {
    let text = load(RX, 0x1000, WINDOW_END - 0x1000).sized(0x100, 0x1000);
    let plan = validate(&image(WINDOW_END - 0x1000, &[text]), &POLICY).unwrap();
    assert_eq!(plan.segments().count(), 1);
}

#[test]
fn truncated_header_is_rejected() {
    assert_eq!(validate(&[], &POLICY), Err(ElfError::TruncatedHeader));
    assert_eq!(
        validate(&valid_image()[..63], &POLICY),
        Err(ElfError::TruncatedHeader)
    );
}

#[test]
fn bad_identification_is_rejected() {
    let cases: [(usize, u8, ElfError); 4] = [
        (0, 0x7e, ElfError::BadMagic),
        (4, 1, ElfError::BadClass),
        (5, 2, ElfError::BadEndianness),
        (6, 0, ElfError::BadVersion),
    ];
    for (at, value, expected) in cases {
        let mut bytes = valid_image();
        bytes[at] = value;
        assert_eq!(validate(&bytes, &POLICY), Err(expected), "byte {at}");
    }
}

#[test]
fn wrong_header_fields_are_rejected() {
    let mut bytes = valid_image();
    put32(&mut bytes, 20, 2);
    assert_eq!(validate(&bytes, &POLICY), Err(ElfError::BadVersion));

    let mut bytes = valid_image();
    put16(&mut bytes, 16, 3); // ET_DYN: shared object or PIE
    assert_eq!(validate(&bytes, &POLICY), Err(ElfError::NotExecutable));

    let mut bytes = valid_image();
    put16(&mut bytes, 18, 3); // EM_386
    assert_eq!(validate(&bytes, &POLICY), Err(ElfError::WrongMachine));

    let mut bytes = valid_image();
    put16(&mut bytes, 54, 32);
    assert_eq!(
        validate(&bytes, &POLICY),
        Err(ElfError::BadProgramHeaderSize)
    );
}

#[test]
fn program_header_count_is_bounded() {
    let mut bytes = valid_image();
    put16(&mut bytes, 56, 0);
    assert_eq!(
        validate(&bytes, &POLICY),
        Err(ElfError::BadProgramHeaderCount)
    );
    put16(&mut bytes, 56, MAX_PROGRAM_HEADERS + 1);
    assert_eq!(
        validate(&bytes, &POLICY),
        Err(ElfError::BadProgramHeaderCount)
    );
}

#[test]
fn program_header_table_must_lie_inside_the_file() {
    let bytes = valid_image();
    // Table truncated: the file ends in the middle of the headers.
    let truncated = &bytes[..HEADER_SIZE + PROGRAM_HEADER_SIZE + 10];
    assert_eq!(
        validate(truncated, &POLICY),
        Err(ElfError::ProgramHeadersOutOfBounds)
    );

    let mut bytes = valid_image();
    let len = to_u64(bytes.len());
    put64(&mut bytes, 32, len);
    assert_eq!(
        validate(&bytes, &POLICY),
        Err(ElfError::ProgramHeadersOutOfBounds)
    );

    let mut bytes = valid_image();
    put64(&mut bytes, 32, u64::MAX - 8);
    assert_eq!(
        validate(&bytes, &POLICY),
        Err(ElfError::ProgramHeadersOutOfBounds)
    );
}

#[test]
fn dynamic_linking_and_thread_local_storage_of_1_0_are_rejected() {
    for kind in [PT_DYNAMIC, PT_INTERP, PT_SHLIB, PT_TLS] {
        let mut segments = valid_segments();
        segments.push(other(kind));
        assert_eq!(
            with_segments(segments),
            Err(ElfError::UnsupportedSegment(kind))
        );
    }
}

#[test]
fn too_many_load_segments_are_rejected() {
    let mut segments = valid_segments();
    for index in 0..to_u64(MAX_SEGMENTS) {
        let page = 0x10 + index;
        segments.push(load(R, page * PAGE_SIZE, BASE + page * PAGE_SIZE).sized(8, 8));
    }
    assert_eq!(with_segments(segments), Err(ElfError::TooManySegments));
}

#[test]
fn no_load_segments_is_rejected() {
    let headers = [other(0x6474_e551)];
    assert_eq!(
        validate(&image(BASE, &headers), &POLICY),
        Err(ElfError::NoLoadableSegments)
    );
}

#[test]
fn empty_segment_is_rejected() {
    assert_eq!(
        replace(1, load(R, 0x2000, BASE + 0x1000).sized(0, 0)),
        Err(ElfError::EmptySegment)
    );
}

#[test]
fn file_size_larger_than_memory_size_is_rejected() {
    assert_eq!(
        replace(1, load(R, 0x2000, BASE + 0x1000).sized(0x80, 0x40)),
        Err(ElfError::FileSizeExceedsMemorySize)
    );
}

#[test]
fn file_bytes_outside_the_image_are_rejected() {
    let mut bytes = valid_image();
    let len = to_u64(bytes.len());
    // Segment 1's file bytes point past the end of the file.
    let at = HEADER_SIZE + PROGRAM_HEADER_SIZE;
    put64(&mut bytes, at + 8, len - 0x10);
    put64(
        &mut bytes,
        at + 16,
        BASE + 0x1000 + (len - 0x10) % PAGE_SIZE,
    );
    assert_eq!(
        validate(&bytes, &POLICY),
        Err(ElfError::FileRangeOutOfBounds)
    );

    let mut bytes = valid_image();
    put64(&mut bytes, at + 8, u64::MAX - 0x10);
    assert_eq!(validate(&bytes, &POLICY), Err(ElfError::AddressOverflow));
}

#[test]
fn address_overflow_is_rejected() {
    assert_eq!(
        replace(1, load(R, 0x2000, u64::MAX - 0xfff).sized(0x40, 0x2000)),
        Err(ElfError::AddressOverflow)
    );
}

#[test]
fn a_segment_in_the_last_page_of_the_address_space_is_rejected() {
    // The window allows the whole address space, so only the page-rounded
    // end (which does not fit in a u64) can refuse the segment.
    let policy = Policy {
        window_start: 0,
        window_end: u64::MAX,
        reserved: &[],
        ..POLICY
    };
    let vaddr = u64::MAX - 0xfff;
    let text = load(RX, 0x1000, vaddr).sized(0x100, 0x800);

    assert_eq!(
        validate(&image(vaddr + 0x10, &[text]), &policy),
        Err(ElfError::AddressOverflow)
    );
}

#[test]
fn segments_outside_the_window_are_rejected() {
    let cases = [
        WINDOW_START - PAGE_SIZE, // below
        WINDOW_END,               // above
        0xffff_8000_0000_0000,    // kernel half
        0x1000,                   // low memory
    ];
    for vaddr in cases {
        assert_eq!(
            replace(1, load(R, 0x2000, vaddr)),
            Err(ElfError::OutsideWindow),
            "{vaddr:#x}"
        );
    }
    // Straddling the end of the window.
    assert_eq!(
        replace(1, load(R, 0x2000, WINDOW_END - 0x1000).sized(0x40, 0x2000)),
        Err(ElfError::OutsideWindow)
    );
}

#[test]
fn segments_touching_reserved_pages_are_rejected() {
    let (stack_guard, _) = RESERVED[0];
    assert_eq!(
        replace(1, load(R, 0x2000, stack_guard)),
        Err(ElfError::OverlapsReserved)
    );
    // Ends inside the reserved range.
    assert_eq!(
        replace(
            1,
            load(R, 0x2000, stack_guard - PAGE_SIZE).sized(0x40, PAGE_SIZE + 8)
        ),
        Err(ElfError::OverlapsReserved)
    );
}

#[test]
fn misaligned_segments_are_rejected() {
    assert_eq!(
        replace(1, load(R, 0x2000, BASE + 0x1010)),
        Err(ElfError::Misaligned)
    );
}

#[test]
fn writable_and_executable_segments_are_rejected() {
    assert_eq!(
        replace(
            0,
            load(PF_R | PF_W | PF_X, 0x1000, BASE).sized(0x100, 0x100)
        ),
        Err(ElfError::WritableAndExecutable)
    );
}

#[test]
fn overlapping_segments_are_rejected() {
    // Byte overlap.
    assert_eq!(
        replace(1, load(R, 0x1080, BASE + 0x80)),
        Err(ElfError::Overlapping)
    );
    // No byte overlap, but the same page: text ends at +0x100, this starts at
    // +0x800 in the same page, with different permissions.
    assert_eq!(
        replace(1, load(R, 0x1800, BASE + 0x800)),
        Err(ElfError::Overlapping)
    );
    // BSS running into the next segment's page.
    let segments = vec![
        load(RX, 0x1000, BASE).sized(0x100, 0x100),
        load(RW, 0x2000, BASE + 0x1000).sized(0x30, 0x1001),
        load(R, 0x3000, BASE + 0x2000),
    ];
    assert_eq!(with_segments(segments), Err(ElfError::Overlapping));
}

#[test]
fn entry_outside_any_segment_is_rejected() {
    let bytes = image(BASE + 0x10_0000, &valid_segments());
    assert_eq!(validate(&bytes, &POLICY), Err(ElfError::EntryNotExecutable));
}

#[test]
fn entry_in_a_non_executable_segment_is_rejected() {
    for entry in [BASE + 0x1000, BASE + 0x2000] {
        let bytes = image(entry, &valid_segments());
        assert_eq!(validate(&bytes, &POLICY), Err(ElfError::EntryNotExecutable));
    }
}

#[test]
fn entry_just_past_the_executable_segment_is_rejected() {
    let bytes = image(BASE + 0x100, &valid_segments());
    assert_eq!(validate(&bytes, &POLICY), Err(ElfError::EntryNotExecutable));
    let bytes = image(BASE + 0xff, &valid_segments());
    assert!(validate(&bytes, &POLICY).is_ok());
}

#[test]
fn images_over_the_page_budget_are_rejected() {
    let policy = Policy {
        max_pages: 3,
        ..POLICY
    };
    // The valid image needs 4 pages (1 + 1 + 2).
    assert_eq!(validate(&valid_image(), &policy), Err(ElfError::TooLarge));
    let policy = Policy {
        max_pages: 4,
        ..POLICY
    };
    assert!(validate(&valid_image(), &policy).is_ok());
}

#[test]
fn errors_describe_themselves() {
    assert_eq!(
        ElfError::UnsupportedSegment(PT_TLS).to_string(),
        "unsupported segment type 0x7"
    );
    let error: &dyn core::error::Error = &ElfError::BadMagic;
    assert_eq!(error.to_string(), "not an ELF image");
}
