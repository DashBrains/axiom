use super::*;

extern crate std;
use std::vec;
use std::vec::Vec;

const TEXT: usize = 0x1000;
const DATA: usize = 0x2000;
const TEXT_VADDR: u64 = 0x8000;
const DATA_VADDR: u64 = 0xa000;
const TEXT_HEADER: usize = 64;
const DATA_HEADER: usize = 120;
const DYNAMIC_HEADER: usize = 176;

fn write16(bytes: &mut [u8], offset: usize, value: u16) {
    bytes[offset..offset + 2].copy_from_slice(&value.to_le_bytes());
}

fn write32(bytes: &mut [u8], offset: usize, value: u32) {
    bytes[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
}

fn write64(bytes: &mut [u8], offset: usize, value: u64) {
    bytes[offset..offset + 8].copy_from_slice(&value.to_le_bytes());
}

fn set_dynamic_size(bytes: &mut [u8], size: usize) {
    write64(bytes, DYNAMIC_HEADER + 32, size as u64);
    write64(bytes, DYNAMIC_HEADER + 40, size as u64);
}

fn write_dynamic(bytes: &mut [u8], index: usize, (tag, value): (u64, u64)) {
    let offset = DATA + index * DYNAMIC_BYTES;
    write64(bytes, offset, tag);
    write64(bytes, offset + 8, value);
}

fn kernel_file() -> Vec<u8> {
    let mut bytes = vec![0; DATA + 128];
    bytes[..7].copy_from_slice(b"\x7fELF\x02\x01\x01");
    write16(&mut bytes, 16, 3);
    write16(&mut bytes, 18, 183);
    write32(&mut bytes, 20, 1);
    write64(&mut bytes, 24, TEXT_VADDR);
    write64(&mut bytes, 32, 64);
    write16(&mut bytes, 52, 64);
    write16(&mut bytes, 54, 56);
    write16(&mut bytes, 56, 3);

    for (header, offset, addr, flags) in [
        (TEXT_HEADER, TEXT, TEXT_VADDR, 5),
        (DATA_HEADER, DATA, DATA_VADDR, 6),
    ] {
        write32(&mut bytes, header, 1);
        write32(&mut bytes, header + 4, flags);
        write64(&mut bytes, header + 8, offset as u64);
        write64(&mut bytes, header + 16, addr);
        write64(&mut bytes, header + 32, 128);
        write64(&mut bytes, header + 40, 256);
        write64(&mut bytes, header + 48, PAGE_SIZE as u64);
    }

    // The relocation table is in text's file data. The dynamic table is
    // in data's file range. The relocation writes a pointer into data's BSS.
    write32(&mut bytes, DYNAMIC_HEADER, 2);
    write64(&mut bytes, DYNAMIC_HEADER + 8, DATA as u64);
    write64(&mut bytes, DYNAMIC_HEADER + 16, DATA_VADDR);
    set_dynamic_size(&mut bytes, 64);

    write_dynamic(&mut bytes, 0, (7, TEXT_VADDR + 32));
    write_dynamic(&mut bytes, 1, (8, RELA_BYTES as u64));
    write_dynamic(&mut bytes, 2, (9, RELA_BYTES as u64));

    write64(&mut bytes, TEXT + 32, DATA_VADDR + 128);
    write64(&mut bytes, TEXT + 40, RELATIVE_AARCH64);
    write64(&mut bytes, TEXT + 48, TEXT_VADDR + 4);
    bytes[TEXT..TEXT + 8].copy_from_slice(b"CODEHERE");
    bytes
}

#[test]
fn copies_segments_relocates_from_nonzero_virtual_base_and_clears_gaps_and_bss() {
    let bytes = kernel_file();
    let image = Image::parse(&bytes).unwrap();
    assert_eq!(image.image_bytes(), 3 * PAGE_SIZE);
    assert_eq!(
        image.regions().collect::<Vec<_>>(),
        [
            (0..PAGE_SIZE, Permissions::Code),
            (2 * PAGE_SIZE..3 * PAGE_SIZE, Permissions::Data),
        ],
    );

    let base = 0x40_0000;
    let mut allocation = vec![0xa5; image.image_bytes()];
    assert_eq!(image.load(&mut allocation, base), Ok(base));
    assert_eq!(&allocation[..8], b"CODEHERE");
    assert_eq!(&allocation[PAGE_SIZE..2 * PAGE_SIZE], &[0; PAGE_SIZE]);
    let bss = 2 * PAGE_SIZE + 128;
    assert_eq!(read_u64(&allocation, bss), Some(base as u64 + 4));
    assert!(allocation[bss + 8..].iter().all(|&byte| byte == 0));

    assert_eq!(
        image.load(&mut allocation, base + 1),
        Err(ElfError::Destination)
    );
    assert_eq!(
        image.load(&mut allocation[..PAGE_SIZE], base),
        Err(ElfError::Destination)
    );
    let overflowing = usize::MAX & !(PAGE_SIZE - 1);
    assert_eq!(
        image.load(&mut allocation, overflowing),
        Err(ElfError::Destination)
    );
}

#[test]
fn rejects_wrong_identity_header_and_file_limits() {
    for (offset, value) in [
        (0, 0),
        (4, 1),
        (5, 2),
        (6, 0),
        (16, 2),
        (18, 62),
        (20, 0),
        (48, 1),
        (52, 0),
        (54, 0),
    ] {
        let mut bytes = kernel_file();
        bytes[offset] = value;
        assert_eq!(
            Image::parse(&bytes).unwrap_err(),
            ElfError::Header,
            "offset {offset}"
        );
    }
    let mut bytes = kernel_file();
    assert_eq!(Image::parse(&bytes[..63]).unwrap_err(), ElfError::Header);
    assert_eq!(
        Image::parse(&bytes[..175]).unwrap_err(),
        ElfError::ProgramHeaders
    );
    write16(&mut bytes, 56, u16::MAX);
    assert_eq!(Image::parse(&bytes).unwrap_err(), ElfError::ProgramHeaders);
    write64(&mut bytes, 32, u64::MAX);
    write16(&mut bytes, 56, 3);
    assert_eq!(Image::parse(&bytes).unwrap_err(), ElfError::ProgramHeaders);
    assert_eq!(
        Image::parse(&vec![0; MAX_FILE_BYTES + 1]).unwrap_err(),
        ElfError::FileSize
    );
}

#[test]
fn rejects_a_file_cut_at_any_elf_or_program_header_byte() {
    let bytes = kernel_file();
    for end in 0..DYNAMIC_HEADER + PROGRAM_HEADER_BYTES {
        let expected = if end < ELF_HEADER_BYTES {
            ElfError::Header
        } else {
            ElfError::ProgramHeaders
        };
        assert_eq!(
            Image::parse(&bytes[..end]).unwrap_err(),
            expected,
            "cut at byte {end}"
        );
    }
}

#[test]
fn requires_the_program_header_table_after_the_elf_header() {
    let mut bytes = kernel_file();
    // Starting here would treat the end of the ELF header as PT_NULL,
    // followed by all three valid program headers.
    write64(&mut bytes, 32, 8);
    write16(&mut bytes, 56, 4);
    assert_eq!(Image::parse(&bytes).unwrap_err(), ElfError::ProgramHeaders);
}

#[test]
fn caps_the_program_headers_even_if_they_fit_in_the_file() {
    let mut bytes = kernel_file();
    // The spare PT_NULL headers fit in the padding before the text segment.
    write16(&mut bytes, 56, u16::try_from(MAX_HEADERS).unwrap());
    assert!(Image::parse(&bytes).is_ok());
    write16(&mut bytes, 56, u16::try_from(MAX_HEADERS + 1).unwrap());
    assert_eq!(Image::parse(&bytes).unwrap_err(), ElfError::ProgramHeaders);
    write16(&mut bytes, 56, 0);
    assert_eq!(Image::parse(&bytes).unwrap_err(), ElfError::ProgramHeaders);
}

#[test]
fn requires_at_least_one_load_segment() {
    let mut bytes = kernel_file();
    write32(&mut bytes, TEXT_HEADER, 0);
    write32(&mut bytes, DATA_HEADER, 0);
    assert_eq!(Image::parse(&bytes).unwrap_err(), ElfError::LoadSegment);
}

#[test]
fn rejects_interpreter_tls_and_unsupported_segment_types() {
    for kind in [3, 7, 0x6474_e551] {
        let mut bytes = kernel_file();
        write32(&mut bytes, DYNAMIC_HEADER, kind);
        assert_eq!(
            Image::parse(&bytes).unwrap_err(),
            ElfError::UnsupportedSegment
        );
    }
}

#[test]
fn rejects_bad_load_segments_and_entry() {
    for (field, value) in [
        (8, TEXT as u64 + 1),                // file alignment
        (8, (DATA + PAGE_SIZE) as u64),      // file range
        (16, TEXT_VADDR + 4),                // virtual alignment
        (16, DATA_VADDR + PAGE_SIZE as u64), // nonascending
        (32, 512),                           // file size > memory size
        (40, u64::MAX),                      // extent overflow
        (48, 1),                             // advertised alignment
    ] {
        let mut bytes = kernel_file();
        write64(&mut bytes, TEXT_HEADER + field, value);
        assert_eq!(
            Image::parse(&bytes).unwrap_err(),
            ElfError::LoadSegment,
            "field {field} value {value}"
        );
    }

    let mut bytes = kernel_file();
    write64(&mut bytes, TEXT_HEADER + 40, 3 * PAGE_SIZE as u64);
    assert_eq!(Image::parse(&bytes).unwrap_err(), ElfError::LoadSegment);
    let mut bytes = kernel_file();
    write64(&mut bytes, DATA_HEADER + 40, MAX_IMAGE_BYTES as u64 + 1);
    assert_eq!(Image::parse(&bytes).unwrap_err(), ElfError::ImageSize);
    let mut bytes = kernel_file();
    write64(&mut bytes, DATA_HEADER + 32, 0);
    write64(&mut bytes, DATA_HEADER + 40, 0);
    assert_eq!(Image::parse(&bytes).unwrap_err(), ElfError::LoadSegment);
    let mut bytes = kernel_file();
    write32(&mut bytes, DATA_HEADER + 4, 7);
    assert_eq!(Image::parse(&bytes).unwrap_err(), ElfError::LoadSegment);

    for entry in [TEXT_VADDR + 2, TEXT_VADDR + 128, DATA_VADDR] {
        let mut bytes = kernel_file();
        write64(&mut bytes, 24, entry);
        assert_eq!(Image::parse(&bytes).unwrap_err(), ElfError::Entry);
    }
}

#[test]
fn rejects_dynamic_tables_outside_file_data_or_requesting_dynamic_linking() {
    let mut bytes = kernel_file();
    bytes.resize(DATA + 256, 0);
    write64(&mut bytes, DYNAMIC_HEADER + 8, DATA as u64 + 128);
    write64(&mut bytes, DYNAMIC_HEADER + 16, DATA_VADDR + 128);
    assert_eq!(Image::parse(&bytes).unwrap_err(), ElfError::DynamicTable);

    for tag in [1, 17, 22, 23, 35] {
        let mut bytes = kernel_file();
        write64(&mut bytes, DATA, tag);
        assert_eq!(Image::parse(&bytes).unwrap_err(), ElfError::DynamicTable);
    }

    let mut bytes = kernel_file();
    set_dynamic_size(&mut bytes, 48);
    assert_eq!(Image::parse(&bytes).unwrap_err(), ElfError::DynamicTable);
}

#[test]
fn rejects_two_dynamic_segments() {
    let mut bytes = kernel_file();
    bytes.copy_within(
        DYNAMIC_HEADER..DYNAMIC_HEADER + PROGRAM_HEADER_BYTES,
        DYNAMIC_HEADER + PROGRAM_HEADER_BYTES,
    );
    write16(&mut bytes, 56, 4);
    assert_eq!(
        Image::parse(&bytes).unwrap_err(),
        ElfError::UnsupportedSegment
    );
}

#[test]
fn requires_dynamic_file_offset_and_address_to_name_the_same_bytes() {
    let mut bytes = kernel_file();
    bytes.copy_within(DATA..DATA + 64, DATA + 64);
    write64(&mut bytes, DYNAMIC_HEADER + 8, (DATA + 64) as u64);
    assert_eq!(Image::parse(&bytes).unwrap_err(), ElfError::DynamicTable);
}

#[test]
fn requires_dynamic_memory_size_to_match_file_size() {
    for memory_size in [0, 63, 65] {
        let mut bytes = kernel_file();
        write64(&mut bytes, DYNAMIC_HEADER + 40, memory_size);
        assert_eq!(Image::parse(&bytes).unwrap_err(), ElfError::DynamicTable);
    }
}

#[test]
fn caps_the_dynamic_entries_and_requires_whole_entries() {
    let mut bytes = kernel_file();
    let max_size = MAX_DYNAMIC_ENTRIES * DYNAMIC_BYTES;
    let extra_size = max_size + DYNAMIC_BYTES;
    bytes.resize(DATA + extra_size, 0);
    write64(&mut bytes, DATA_HEADER + 32, extra_size as u64);
    write64(&mut bytes, DATA_HEADER + 40, extra_size as u64);

    set_dynamic_size(&mut bytes, max_size);
    assert!(Image::parse(&bytes).is_ok());
    for invalid_size in [max_size + 1, extra_size] {
        set_dynamic_size(&mut bytes, invalid_size);
        assert_eq!(Image::parse(&bytes).unwrap_err(), ElfError::DynamicTable);
    }
}

#[test]
fn rejects_live_dynamic_entries_after_dt_null() {
    let mut bytes = kernel_file();
    set_dynamic_size(&mut bytes, 5 * DYNAMIC_BYTES);
    write_dynamic(&mut bytes, 4, (21, 0));
    assert_eq!(Image::parse(&bytes).unwrap_err(), ElfError::DynamicTable);
}

#[test]
fn rejects_duplicate_rela_tags() {
    for (tag, value) in [
        (7, TEXT_VADDR + 32),
        (8, RELA_BYTES as u64),
        (9, RELA_BYTES as u64),
    ] {
        let mut bytes = kernel_file();
        set_dynamic_size(&mut bytes, 5 * DYNAMIC_BYTES);
        write_dynamic(&mut bytes, 3, (tag, value));
        assert_eq!(Image::parse(&bytes).unwrap_err(), ElfError::DynamicTable);
    }
}

#[test]
fn restricts_dynamic_debug_and_flags_to_the_static_pie_values() {
    for (tag, valid, invalid) in [(21, 0, 1), (0x6fff_fffb, 0x0800_0000, 0x0800_0001)] {
        let mut bytes = kernel_file();
        set_dynamic_size(&mut bytes, 5 * DYNAMIC_BYTES);
        write_dynamic(&mut bytes, 3, (tag, valid));
        assert!(Image::parse(&bytes).is_ok());
        write_dynamic(&mut bytes, 3, (tag, invalid));
        assert_eq!(Image::parse(&bytes).unwrap_err(), ElfError::DynamicTable);
    }
}

#[test]
fn requires_rela_count_to_match_an_existing_table() {
    let mut bytes = kernel_file();
    set_dynamic_size(&mut bytes, 5 * DYNAMIC_BYTES);
    write_dynamic(&mut bytes, 3, (0x6fff_fff9, 1));
    assert!(Image::parse(&bytes).is_ok());
    write_dynamic(&mut bytes, 3, (0x6fff_fff9, 2));
    assert_eq!(Image::parse(&bytes).unwrap_err(), ElfError::RelocationTable);

    write_dynamic(&mut bytes, 0, (0x6fff_fff9, 1));
    write_dynamic(&mut bytes, 1, (0, 0));
    write_dynamic(&mut bytes, 2, (0, 0));
    write_dynamic(&mut bytes, 3, (0, 0));
    assert_eq!(Image::parse(&bytes).unwrap_err(), ElfError::RelocationTable);
}

#[test]
fn caps_relocations_even_when_the_full_table_is_file_backed() {
    let mut bytes = kernel_file();
    let table_offset = 256;
    let size = table_offset + (MAX_RELOCATIONS + 1) * RELA_BYTES;
    bytes.resize(DATA + size, 0);
    write64(&mut bytes, DATA_HEADER + 32, size as u64);
    write64(&mut bytes, DATA_HEADER + 40, size as u64);
    write_dynamic(&mut bytes, 0, (7, DATA_VADDR + table_offset as u64));

    let entry = bytes[TEXT + 32..TEXT + 32 + RELA_BYTES].to_vec();
    for record in bytes[DATA + table_offset..].as_chunks_mut::<RELA_BYTES>().0 {
        record.copy_from_slice(&entry);
    }

    write_dynamic(&mut bytes, 1, (8, (MAX_RELOCATIONS * RELA_BYTES) as u64));
    assert!(Image::parse(&bytes).is_ok());
    write_dynamic(
        &mut bytes,
        1,
        (8, ((MAX_RELOCATIONS + 1) * RELA_BYTES) as u64),
    );
    assert_eq!(Image::parse(&bytes).unwrap_err(), ElfError::RelocationTable);
}

#[test]
fn rejects_invalid_relocation_tables_and_records() {
    for (field, value) in [
        (8, TEXT_VADDR + 33),               // unaligned table
        (8, TEXT_VADDR + 112),              // extends past file data
        (8, TEXT_VADDR + PAGE_SIZE as u64), // image gap
        (24, 23),                           // partial record
        (40, 16),                           // bad entry size
    ] {
        let mut bytes = kernel_file();
        write64(&mut bytes, DATA + field, value);
        assert_eq!(Image::parse(&bytes).unwrap_err(), ElfError::RelocationTable);
    }

    for (field, value) in [
        (32, DATA_VADDR + 1),                   // target alignment
        (32, TEXT_VADDR),                       // target is read-only
        (32, DATA_VADDR + 256),                 // target outside data
        (40, 257),                              // non-relative relocation
        (40, (1_u64 << 32) | RELATIVE_AARCH64), // nonzero symbol
        (48, TEXT_VADDR + PAGE_SIZE as u64),    // result is in a gap
        (48, u64::MAX),                         // negative addend
    ] {
        let mut bytes = kernel_file();
        write64(&mut bytes, TEXT + field, value);
        assert_eq!(Image::parse(&bytes).unwrap_err(), ElfError::Relocation);
    }

    let mut bytes = kernel_file();
    write64(&mut bytes, DATA_HEADER + 40, 129);
    assert_eq!(Image::parse(&bytes).unwrap_err(), ElfError::Relocation);
}
