use super::*;

const FIRST: usize = 64;
const SECOND: usize = FIRST + 56;
const PHDR: usize = SECOND + 56;
const STACK: usize = PHDR + 56;
const DYNAMIC: usize = STACK + 56;
const BASE: u64 = 0x40_0000;
const DATA: u64 = 0x2000;
const DYN_OFF: usize = 0x2040;
const RELA_OFF: usize = 0x2100;
const REL_OFF: usize = 0x2120;
const RELR_OFF: usize = 0x2140;
const WINDOW: Range<u64> = 0x1_0000..0x3fff_ffff_f000;

fn put(bytes: &mut [u8], offset: usize, value: u64) {
    bytes[offset..offset + 8].copy_from_slice(&value.to_le_bytes());
}

fn header(bytes: &mut [u8], (offset, flags, kind): (usize, u32, u32), fields: [u64; 5]) {
    put(bytes, offset, (u64::from(flags) << 32) | u64::from(kind));
    for (field, value) in [8, 16, 32, 40, 48].into_iter().zip(fields) {
        put(bytes, offset + field, value);
    }
}

fn validate(bytes: &[u8], bias: u64, max_pages: u64) -> Result<LinuxImage<'_>, LinuxError> {
    LinuxImage::new(
        bytes,
        LinuxPlacement {
            bias,
            window: WINDOW,
            max_pages,
        },
    )
}

fn fixture(kind: u16) -> Vec<u8> {
    let pie = kind == ET_DYN;
    let base = if pie { 0 } else { BASE };
    let count = if pie { 5 } else { 4 };
    let phdr_size = 56 * count;
    let mut bytes = vec![0; 0x2200];
    bytes[..7].copy_from_slice(b"\x7fELF\x02\x01\x01");
    bytes[16..18].copy_from_slice(&kind.to_le_bytes());
    bytes[18..24].copy_from_slice(&[62, 0, 1, 0, 0, 0]);
    put(&mut bytes, 24, base + 0x200);
    put(&mut bytes, 32, 64);
    bytes[52..58].copy_from_slice(&[64, 0, 56, 0, u8::try_from(count).unwrap(), 0]);
    header(
        &mut bytes,
        (FIRST, 5, PT_LOAD),
        [0, base, 0x300, 0x1000, 0x1000],
    );
    header(
        &mut bytes,
        (SECOND, 6, PT_LOAD),
        [DATA, base + DATA, 0x200, 0x1000, 0x1000],
    );
    header(
        &mut bytes,
        (PHDR, 4, PT_PHDR),
        [64, base + 64, phdr_size, phdr_size, 8],
    );
    header(&mut bytes, (STACK, 6, PT_GNU_STACK), [0, 0, 0, 0, 16]);
    if pie {
        let tags = [
            (7, RELA_OFF as u64),
            (8, 24),
            (9, 24),
            (0x6fff_fff9, 1),
            (17, REL_OFF as u64),
            (18, 16),
            (19, 16),
            (36, RELR_OFF as u64),
            (35, 16),
            (37, 8),
            (0, 0),
        ];
        let len = tags.len() as u64 * 16;
        header(
            &mut bytes,
            (DYNAMIC, 6, PT_DYNAMIC),
            [DYN_OFF as u64, DYN_OFF as u64, len, len, 8],
        );
        for (pair, (tag, value)) in tags.into_iter().enumerate() {
            put(&mut bytes, DYN_OFF + 16 * pair, tag);
            put(&mut bytes, DYN_OFF + 16 * pair + 8, value);
        }
        put(&mut bytes, RELA_OFF, DATA + 0x300);
        put(&mut bytes, RELA_OFF + 8, 8);
        put(&mut bytes, REL_OFF, DATA + 0x308);
        put(&mut bytes, REL_OFF + 8, 8);
        put(&mut bytes, RELR_OFF, DATA + 0x310);
        put(&mut bytes, RELR_OFF + 8, 0b1011);
    }
    bytes
}

#[test]
fn exec_and_pie_have_checked_addresses_at_two_biases() {
    let bytes = fixture(TYPE_EXECUTABLE);
    let image = validate(&bytes, 0, 2).unwrap();
    assert_eq!(image.entry(), BASE + 0x200);
    assert_eq!(image.program_headers(), (BASE + 64, 56, 4));
    assert_eq!(validate(&bytes, BASE, 2).unwrap_err(), LinuxError::BadBias);
    assert_eq!(
        validate(&bytes, 0, 1).unwrap_err(),
        ElfError::TooLarge.into()
    );

    let bytes = fixture(ET_DYN);
    for bias in [BASE, 0x80_0000] {
        let image = validate(&bytes, bias, 2).unwrap();
        assert_eq!(image.entry(), bias + 0x200);
        assert_eq!(image.program_headers(), (bias + 64, 56, 5));
        assert_eq!(
            image.segments().map(Segment::pages).collect::<Vec<_>>(),
            [(bias, bias + 0x1000), (bias + DATA, bias + DATA + 0x1000),]
        );
    }

    // The first load fits, but adding the bias wraps the second load.
    let mut bytes = bytes;
    put(&mut bytes, SECOND + 16, u64::MAX - 0xfff);
    assert_eq!(
        validate(&bytes, BASE, 2).unwrap_err(),
        ElfError::AddressOverflow.into()
    );
}

#[test]
fn linux_rejects_bad_loads_and_first_load_header_mismatches() {
    for (offset, value, error) in [
        (
            FIRST + 32,
            0x1001,
            ElfError::FileSizeExceedsMemorySize.into(),
        ),
        (SECOND + 32, 0x201, ElfError::FileRangeOutOfBounds.into()),
        (SECOND + 16, BASE, ElfError::Overlapping.into()),
        (SECOND + 16, WINDOW.end, ElfError::OutsideWindow.into()),
        (FIRST + 48, 0x3000, ElfError::Misaligned.into()),
        (STACK, 3, ElfError::UnsupportedSegment(3).into()),
        (PHDR + 16, BASE + 72, LinuxError::BadProgramHeaderMapping),
        (FIRST + 32, 0x100, LinuxError::BadProgramHeaderMapping),
        (
            STACK,
            (7 << 32) | u64::from(PT_GNU_STACK),
            LinuxError::ExecutableStack,
        ),
        (
            FIRST,
            (7 << 32) | u64::from(PT_LOAD),
            ElfError::WritableAndExecutable.into(),
        ),
        (24, BASE + DATA, ElfError::EntryNotExecutable.into()),
    ] {
        let mut bytes = fixture(TYPE_EXECUTABLE);
        put(&mut bytes, offset, value);
        assert_eq!(
            validate(&bytes, 0, 2).unwrap_err(),
            error,
            "field at {offset}"
        );
    }

    let mut bytes = fixture(ET_DYN);
    put(&mut bytes, FIRST + 48, 0x20_0000);
    assert_eq!(
        validate(&bytes, 0x41_0000, 2).unwrap_err(),
        LinuxError::BadBias
    );
    let mut bytes = fixture(TYPE_EXECUTABLE);
    let (first, second) = bytes[FIRST..PHDR].split_at_mut(56);
    first.swap_with_slice(second);
    assert_eq!(
        validate(&bytes, 0, 2).unwrap_err(),
        LinuxError::BadProgramHeaderMapping
    );
    assert_eq!(
        validate(&bytes[..FIRST + 5], 0, 2).unwrap_err(),
        ElfError::ProgramHeadersOutOfBounds.into()
    );
}

#[test]
fn relocation_tables_and_targets_stay_inside_their_loads() {
    for (offset, value, error) in [
        (DYNAMIC + 8, 0x2048, LinuxError::BadDynamicTable),
        (DYN_OFF, 1, LinuxError::UnsupportedDynamicTag(1)),
        (DYN_OFF + 16, 0, LinuxError::BadRelocation),
        (DYN_OFF + 16 + 8, 25, LinuxError::BadRelocation),
        (DYN_OFF + 48 + 8, 2, LinuxError::BadRelocation),
        (DYN_OFF + 16 * 10, 21, LinuxError::BadDynamicTable),
        (DYN_OFF + 16 * 7 + 8, 0x21f8, LinuxError::BadRelocation),
        (
            DYN_OFF + 16 * 7 + 8,
            u64::MAX - 7,
            LinuxError::BadRelocation,
        ),
        (RELA_OFF + 8, 37, LinuxError::UnsupportedRelocation(37)),
        (
            REL_OFF + 8,
            (1 << 32) | 8,
            LinuxError::UnsupportedRelocation((1 << 32) | 8),
        ),
        (RELA_OFF, 0x100, LinuxError::BadRelocation),
        (REL_OFF, 0x2ffc, LinuxError::BadRelocation),
        (RELR_OFF, 3, LinuxError::BadRelocation),
        (RELR_OFF, 0x2ff8, LinuxError::BadRelocation),
    ] {
        let mut bytes = fixture(ET_DYN);
        put(&mut bytes, offset, value);
        assert_eq!(
            validate(&bytes, BASE, 2).unwrap_err(),
            error,
            "field at {offset:#x}"
        );
    }
}

#[test]
fn header_address_accounts_for_a_nonzero_load_offset() {
    let mut bytes = fixture(TYPE_EXECUTABLE);
    bytes.copy_within(FIRST..DYNAMIC, 0x1000 + FIRST);
    put(&mut bytes, 32, 0x1000 + FIRST as u64);
    put(&mut bytes, 0x1000 + FIRST + 8, 0x1000);
    put(&mut bytes, 0x1000 + PHDR + 8, 0x1000 + FIRST as u64);
    let image = validate(&bytes, 0, 2).unwrap();
    assert_eq!(image.program_headers(), (BASE + 64, 56, 4));
}

#[test]
fn relr_can_accompany_an_empty_rela_table() {
    let mut bytes = fixture(ET_DYN);
    put(&mut bytes, DYN_OFF + 8, 0);
    put(&mut bytes, DYN_OFF + 24, 0);
    put(&mut bytes, DYN_OFF + 56, 0);
    let image = validate(&bytes, BASE, 2).unwrap();
    assert_eq!(image.entry(), BASE + 0x200);

    // The empty RELA does not suppress the RELR bitmap validation.
    put(&mut bytes, RELR_OFF, 0x2ff8);
    assert_eq!(
        validate(&bytes, BASE, 2).unwrap_err(),
        LinuxError::BadRelocation
    );
}

#[test]
fn load_requires_a_linux_permission() {
    let mut bytes = fixture(TYPE_EXECUTABLE);
    let native_policy = Policy {
        kernel_abi: abi::version::CURRENT,
        window_start: WINDOW.start,
        window_end: WINDOW.end,
        reserved: &[],
        max_pages: 2,
    };
    for flags in [0, 0x8000_0000_u32] {
        put(
            &mut bytes,
            SECOND,
            (u64::from(flags) << 32) | u64::from(PT_LOAD),
        );
        assert_eq!(
            validate(&bytes, 0, 2).unwrap_err(),
            LinuxError::InaccessibleSegment
        );
        let native = crate::validate(&bytes, &native_policy).unwrap();
        assert_eq!(
            native.segments().nth(1).unwrap().permissions,
            crate::Permissions::Read
        );
    }
}

#[test]
fn program_header_table_requires_eight_byte_alignment() {
    let mut bytes = fixture(TYPE_EXECUTABLE);
    put(&mut bytes, PHDR, 0);
    bytes.copy_within(FIRST..DYNAMIC, FIRST + 1);
    put(&mut bytes, 32, FIRST as u64 + 1);

    assert_eq!(
        validate(&bytes, 0, 2).unwrap_err(),
        LinuxError::BadProgramHeaderMapping
    );
}

#[test]
fn tls_alignment_is_independent_of_bias_and_empty_tls_needs_no_file_bytes() {
    let mut bytes = fixture(ET_DYN);
    let bias = BASE + PAGE_SIZE;
    for fields in [
        [DATA + 16, DATA + 16, 8, 64, 2 * PAGE_SIZE],
        [u64::MAX, DATA, 0, 64, 64],
    ] {
        header(&mut bytes, (STACK, PF_R, PT_TLS), fields);
        let image = validate(&bytes, bias, 2).unwrap();
        assert_eq!(image.segments().count(), 2);
    }
}

#[test]
fn tls_rejects_invalid_alignment_sizes_and_file_spans() {
    for (fields, error) in [
        ([DATA, DATA, 8, 64, 3], ElfError::BadThreadLocalAlignment),
        ([DATA, DATA, 64, 8, 8], ElfError::FileSizeExceedsMemorySize),
        ([DATA, DATA, 0, 2 * PAGE_SIZE + 1, 8], ElfError::TooLarge),
        ([0x21f8, 0x21f8, 16, 64, 8], ElfError::FileRangeOutOfBounds),
        ([0x1000, 0x1000, 8, 64, 8], ElfError::ThreadLocalNotLoaded),
        ([DATA, DATA + 1, 8, 64, 8], ElfError::Misaligned),
    ] {
        let mut bytes = fixture(ET_DYN);
        header(&mut bytes, (STACK, PF_R, PT_TLS), fields);
        assert_eq!(
            validate(&bytes, BASE + PAGE_SIZE, 2).unwrap_err(),
            error.into(),
            "{fields:?}"
        );
    }
}
